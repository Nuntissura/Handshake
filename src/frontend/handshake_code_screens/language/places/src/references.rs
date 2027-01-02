//! The list of references, calls and types, with the earlier ones.

use std::rc::Rc;

use handshake_code_editor_panels_model::path_from_lsp_uri;
use handshake_page_view::{
    Act, Actor, Block, Button, Choice, Command, Context, List, Look, OpenTarget, Page, Row, Wish, Words,
};
use serde_json::Value;

use crate::found::{short, Target};
use crate::outline::kind;
use crate::state::{Content, Found, How, Places, What};
use crate::tree::{Node, Opened};

pub(crate) const PART: &str = "references";
const LIST: &str = "references.list";
const EARLIER: &str = "references.earlier";
const TURN: &str = "references.turn";

/// What a row of the list of places stands for.
#[derive(Clone, Copy)]
enum Line {
    /// The file of the place with this number, and how many are in it.
    File(usize, usize),
    Place(usize),
}

pub(crate) struct ReferencesPage {
    places: Places,
    wishes: Vec<Wish>,
}

fn lines(targets: &[Target]) -> Vec<Line> {
    let mut lines: Vec<Line> = Vec::with_capacity(targets.len());
    let mut file = 0;
    for (at, target) in targets.iter().enumerate() {
        if at == 0 || targets[at - 1].path != target.path {
            file = lines.len();
            lines.push(Line::File(at, 0));
        }
        if let Line::File(_, count) = &mut lines[file] {
            *count += 1;
        }
        lines.push(Line::Place(at));
    }
    lines
}

fn of_node(node: &Node) -> Row {
    let sign = match node.opened {
        Opened::Closed => "+ ",
        Opened::Open => "- ",
        Opened::Reading => "… ",
        Opened::Empty => "  ",
    };
    let (_, words) = kind(node.item.kind);
    let file = path_from_lsp_uri(&node.item.place.uri);
    let file = file.and_then(|path| Some(path.file_name()?.to_string_lossy().into_owned())).unwrap_or_default();
    let mut all = vec![
        Words::new(sign, Look::Code),
        Words::new(&node.item.name, Look::Strong),
        Words::new(format!("  {words}"), Look::Quiet),
        Words::new(format!("   {file}:{}", node.item.place.range.start.line + 1), Look::Quiet),
    ];
    if node.item.calls.len() > 1 {
        all.push(Words::new(format!("   {} times", node.item.calls.len()), Look::Quiet));
    }
    Row { words: all, level: node.level, ..Row::default() }
}

impl ReferencesPage {
    pub fn new(places: Places) -> Self {
        Self { places, wishes: Vec::new() }
    }

    fn list(&self, found: &Found) -> List {
        let (rows, selected, row): (_, _, Rc<dyn Fn(usize) -> Row>) = match &found.content {
            Content::Places(targets) => {
                let (targets, lines, folders) = (Rc::clone(targets), lines(targets), self.places.folders());
                let selected = lines.iter().position(|line| matches!(line, Line::Place(at) if *at == found.selected));
                let rows = lines.len();
                let row = move |at: usize| match lines[at] {
                    Line::File(first, count) => {
                        let words = Words::new(short(&targets[first].path, &folders), Look::Strong);
                        Row { words: vec![words, Words::new(format!("   {count}"), Look::Quiet)], ..Row::default() }
                    }
                    Line::Place(at) => {
                        let target = &targets[at];
                        let [before, hit, after] = &target.words;
                        let words = vec![
                            Words::new(format!("{}  ", target.line), Look::Quiet),
                            Words::new(before, Look::Code),
                            Words::new(hit, Look::Found),
                            Words::new(after, Look::Code),
                        ];
                        Row { words, level: 1, ..Row::default() }
                    }
                };
                (rows, selected, Rc::new(row))
            }
            Content::Tree(tree, _) => {
                let rows: Vec<Row> = tree.nodes.iter().map(of_node).collect();
                let selected = found.selected.min(rows.len().saturating_sub(1));
                (rows.len(), Some(selected), Rc::new(move |at: usize| rows[at].clone()))
            }
        };
        List { id: LIST.to_owned(), name: found.title.clone(), rows, selected, shown: 0, field: None, row }
    }

    /// The keys or the pointer came to a row, or it was chosen.
    fn row(&mut self, at: usize, chosen: bool) {
        let (target, branch) = self.places.with(|state| {
            let shown = state.shown;
            let Some(found) = state.found.get_mut(shown) else { return (None, false) };
            match &found.content {
                Content::Places(targets) => match lines(targets).get(at) {
                    Some(Line::File(first, _)) => (Some(targets[*first].clone()), false),
                    Some(Line::Place(place)) => {
                        found.selected = *place;
                        (Some(targets[*place].clone()), false)
                    }
                    None => (None, false),
                },
                Content::Tree(..) => {
                    found.selected = at;
                    (None, true)
                }
            }
        });
        if !chosen {
            return;
        }
        if let Some(target) = target {
            let (line, column) = (Some(target.line), Some(target.column));
            self.wishes.push(Wish::Open(OpenTarget::File { path: target.path, line, column }));
        } else if branch {
            self.places.open_branch(at);
        }
    }

    /// Goes to what a row of the tree stands for: the first call, or else the name.
    fn open_node(&mut self) -> Option<()> {
        let (path, place) = self.places.with(|state| {
            let found = state.found.get(state.shown)?;
            let Content::Tree(tree, _) = &found.content else { return None };
            let item = &tree.nodes.get(found.selected)?.item;
            Some((path_from_lsp_uri(&item.place.uri)?, item.calls.first().copied().unwrap_or(item.place.range)))
        })?;
        let (line, column) = (Some(place.start.line + 1), Some(place.start.character + 1));
        self.wishes.push(Wish::Open(OpenTarget::File { path, line, column }));
        Some(())
    }
}

fn button(id: &str, label: &str) -> Button {
    let label = label.to_owned();
    Button { id: id.to_owned(), name: label.clone(), label, ask: None, disabled: None, on: None }
}

impl Page for ReferencesPage {
    fn person_left(&mut self) {
        self.places.with(|state| *state = Default::default());
        self.wishes.clear();
    }

    fn update(&mut self) {
        self.places.frame();
        if self.places.with(|state| std::mem::take(&mut state.show_list)) {
            self.wishes.push(Wish::Show(PART));
        }
    }

    fn blocks(&self) -> Vec<Block> {
        self.places.with(|state| {
            let Some(found) = state.found.get(state.shown) else {
                let words = "Nothing was looked up yet. \"Find All References\", \"Show Call Hierarchy\" and \"Show Type \
                             Hierarchy\" in the code editor fill this list.";
                return vec![Block::Text(Words::new(words, Look::Quiet))];
            };
            let mut blocks = Vec::new();
            if state.found.len() > 1 {
                let options = state.found.iter().map(|found| found.title.clone()).collect();
                let (id, name) = (EARLIER.to_owned(), "What was looked up".to_owned());
                blocks.push(Block::Choice(Choice { id, name, options, chosen: state.shown }));
            } else {
                blocks.push(Block::Heading(Words::new(&found.title, Look::Strong)));
            }
            let mut buttons = Vec::new();
            if let Content::Tree(tree, _) = &found.content {
                let name = found.title.strip_prefix(tree.way.words()).unwrap_or_default();
                buttons.push(button(TURN, &format!("{}{name}", tree.way.other().words())));
                buttons.push(button("references.open", "Go There"));
            }
            buttons.push(button("references.forget", "Forget This List"));
            blocks.push(Block::Buttons(buttons));
            blocks.push(Block::List(self.list(found)));
            blocks
        })
    }

    fn act(&mut self, act: Act, _: Actor) -> Result<(), String> {
        match act {
            Act::Press(id) if id == TURN => self.places.turn(),
            Act::Press(id) if id == "references.open" => drop(self.open_node()),
            Act::Press(_) => self.places.with(|state| {
                if state.shown < state.found.len() {
                    state.found.remove(state.shown);
                }
                state.shown = 0;
            }),
            Act::Choose(_, at) => self.places.with(|state| state.shown = at),
            Act::Move(_, at) => self.row(at, false),
            Act::Pick(_, at) => self.row(at, true),
            _ => {}
        }
        Ok(())
    }

    fn wishes(&mut self) -> Vec<Wish> {
        std::mem::take(&mut self.wishes)
    }

    fn runs(&self) -> &[&'static str] {
        &[
            "go_to_definition",
            "go_to_declaration",
            "go_to_type_definition",
            "go_to_implementation",
            "show_references",
            "peek_definition",
            "peek_type_definition",
            "peek_implementation",
            "peek_references",
            "find_references",
            "find_implementations",
            "show_calls",
            "show_types",
            "next_reference",
            "previous_reference",
            "close_peek",
        ]
    }

    fn key_context(&self) -> Context {
        let names: &[&'static str] = if self.places.has_results() { &["reference-list.hasResult"] } else { &[] };
        Context::of(names)
    }

    fn run(&mut self, command: &'static Command, _: Option<&Value>, _: Actor) -> bool {
        let (what, how) = match command.name {
            "next_reference" => return self.places.next(false),
            "previous_reference" => return self.places.next(true),
            "close_peek" => return self.places.close_peek(),
            "go_to_definition" => (What::Definition, How::Go),
            "go_to_declaration" => (What::Declaration, How::Go),
            "go_to_type_definition" => (What::TypeDefinition, How::Go),
            "go_to_implementation" => (What::Implementation, How::Go),
            "show_references" => (What::References, How::Go),
            "peek_definition" => (What::Definition, How::Peek),
            "peek_type_definition" => (What::TypeDefinition, How::Peek),
            "peek_implementation" => (What::Implementation, How::Peek),
            "peek_references" => (What::References, How::Peek),
            "find_references" => (What::References, How::List),
            "find_implementations" => (What::Implementation, How::List),
            "show_calls" | "show_types" => {
                let Some((document, at)) = self.places.here() else { return false };
                if command.name == "show_calls" {
                    self.places.calls(&document, at);
                } else {
                    self.places.types(&document, at);
                }
                return true;
            }
            _ => return false,
        };
        let Some((document, at)) = self.places.here() else { return false };
        self.places.go(what, how, &document, at);
        true
    }
}
