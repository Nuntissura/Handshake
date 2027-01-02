//! The debug console, the problems that tasks found, and the output of tasks.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use handshake_code_programs::debug::EntryKind;
use handshake_code_programs::tasks::{Problem, Severity, TaskEnd, TaskPhase, TaskRun};
use handshake_page_view::{Act, Actor, Block, Button, Field, List, Look, OpenTarget, Page, Row, Wish, Words};

use crate::state::{Results, State};
use crate::steer::{button, disabled, toggle};
use crate::values::{cut, ValueRows};

const CONSOLE: &str = "debug.console.list";
const TYPED: &str = "debug.console.text";
const PROBLEMS: &str = "debug.problems.list";
const OUTPUT: &str = "debug.output.list";
const INPUT: &str = "debug.output.text";

/// Older lines than these are not shown.
const MOST_ENTRIES: usize = 5_000;

#[derive(Default)]
struct Drawn {
    /// The value of a row in the console, when it has one.
    console: Vec<Option<String>>,
    problems: Vec<Problem>,
}

pub(crate) struct ResultsPage {
    state: Rc<RefCell<State>>,
    drawn: RefCell<Drawn>,
    /// The row that the person went to in the console and in the output. Without one the newest line stays in view.
    at: [Option<usize>; 2],
    wishes: Vec<Wish>,
}

impl ResultsPage {
    pub fn new(state: Rc<RefCell<State>>) -> Self {
        Self { state, drawn: RefCell::default(), at: [None, None], wishes: Vec::new() }
    }
}

fn rows_of(id: &str, name: &str, rows: Vec<Row>, at: Option<usize>) -> Block {
    let rows = Rc::new(rows);
    Block::List(List {
        id: id.to_owned(),
        name: name.to_owned(),
        rows: rows.len(),
        selected: at.or(rows.len().checked_sub(1)),
        shown: 0,
        field: None,
        row: Rc::new(move |at| rows.get(at).cloned().unwrap_or_default()),
    })
}

fn lines<'a>(text: &'a str, look: Look, level: u8) -> impl Iterator<Item = Row> + 'a {
    let line = move |line: &str| Row {
        words: vec![Words::new(cut(&line.replace('\t', "    ")), look)],
        level,
        ..Row::default()
    };
    let plain = strip_ansi_escapes::strip_str(text);
    plain.lines().map(line).collect::<Vec<_>>().into_iter()
}

impl Page for ResultsPage {
    fn blocks(&self) -> Vec<Block> {
        let state = self.state.borrow();
        let Some(programs) = &state.programs else {
            return vec![Block::Text(Words::new("What programs write is shown here.", Look::Quiet))];
        };
        let mut drawn = self.drawn.borrow_mut();
        let runs = programs.tasks().runs();
        drawn.problems = runs.iter().flat_map(|run| run.read(|state| state.problems.clone())).collect();
        let problems = format!("Problems ({})", drawn.problems.len());
        let tab = |id: &str, label: &str, of: Results| Button { on: Some(state.results == of), ..button(id, label) };
        let mut blocks = vec![Block::Buttons(vec![
            tab("debug.show.console", "Debug console", Results::Console),
            tab("debug.show.problems", &problems, Results::Problems),
            tab("debug.show.tasks", "Output of tasks", Results::Tasks),
        ])];
        match state.results {
            Results::Console => blocks.extend(console(&state, &mut drawn, self.at[0])),
            Results::Problems if drawn.problems.is_empty() => {
                blocks.push(Block::Text(Words::new("The tasks found no problems.", Look::Quiet)));
            }
            Results::Problems => {
                let rows = drawn.problems.iter().map(|problem| problem_row(&state, problem)).collect();
                blocks.push(rows_of(PROBLEMS, "Problems. Enter opens the line", rows, Some(0)));
            }
            Results::Tasks => blocks.extend(output(&state, &runs, self.at[1])),
        }
        blocks
    }

    fn wishes(&mut self) -> Vec<Wish> {
        std::mem::take(&mut self.wishes)
    }

    fn act(&mut self, act: Act, _by: Actor) -> Result<(), String> {
        let mut state = self.state.borrow_mut();
        let drawn = self.drawn.borrow();
        match act {
            Act::Press(id) => match id.as_str() {
                "debug.show.console" => state.results = Results::Console,
                "debug.show.problems" => state.results = Results::Problems,
                "debug.show.tasks" => state.results = Results::Tasks,
                "debug.console.clear" => {
                    state.session()?.clear_console();
                    self.at[0] = None;
                }
                "debug.console.end" => self.at[0] = None,
                "debug.output.end" => self.at[1] = None,
                _ => {
                    let Some((name, number)) = id.rsplit_once('-') else { return Ok(()) };
                    let run = number.parse::<u64>().ok();
                    let runs = state.programs()?.tasks().runs();
                    let Some(run) = runs.iter().find(|one| Some(one.id()) == run) else { return Ok(()) };
                    match name {
                        "debug.output.stop" => run.stop(),
                        "debug.output.forget" => state.programs()?.tasks().forget(run.id()),
                        _ => (state.run, self.at[1]) = (Some(run.id()), None),
                    }
                }
            },
            Act::Type(id, text) => drop(state.typed.insert(id, text.into())),
            Act::Enter(id) => {
                let text = state.typed.remove(&id).unwrap_or_default();
                if id == TYPED {
                    state.session()?.run_in_console(&text);
                } else if id == INPUT {
                    shown_run(&state, &state.programs()?.tasks().runs()).ok_or("No task runs.")?.send_line(&text)?;
                }
            }
            Act::Pick(id, row) if id == PROBLEMS => {
                self.wishes.extend(drawn.problems.get(row).map(|problem| {
                    let from_one = |number: usize| u32::try_from(number + 1).ok();
                    let (line, column) = (from_one(problem.line), from_one(problem.column));
                    Wish::Open(OpenTarget::File { path: problem.file.clone(), line, column })
                }));
            }
            Act::Pick(id, row) | Act::Move(id, row) if id == OUTPUT => self.at[1] = Some(row),
            Act::Move(id, row) if id == CONSOLE => self.at[0] = Some(row),
            Act::Pick(id, row) if id == CONSOLE => {
                self.at[0] = Some(row);
                if let Some(Some(node)) = drawn.console.get(row) {
                    toggle(&state.session()?, node);
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn field(state: &State, id: &str, name: &str, hint: &str) -> Block {
    let value = state.text(id).to_owned();
    Block::Field(Field { id: id.to_owned(), name: name.to_owned(), value, hint: hint.to_owned(), error: None })
}

fn console(state: &State, drawn: &mut Drawn, at: Option<usize>) -> Vec<Block> {
    drawn.console.clear();
    let Ok(session) = state.session() else {
        return vec![Block::Text(Words::new("No program is being debugged.", Look::Quiet))];
    };
    let mut rows = Vec::new();
    session.read(|now| {
        let all = now.console.entries();
        let skip = all.len().saturating_sub(MOST_ENTRIES);
        for entry in all.skip(skip) {
            let look = match entry.kind {
                EntryKind::Input => Look::Strong,
                EntryKind::Result | EntryKind::Stdout => Look::Code,
                EntryKind::Error | EntryKind::Stderr | EntryKind::Important => Look::Bad,
                EntryKind::Debugger => Look::Small,
            };
            let level = u8::try_from(entry.depth).unwrap_or(u8::MAX).min(40);
            let mut values = ValueRows::default();
            if let Some(value) = &entry.value {
                values.add(now, value, level, None);
            }
            if values.rows.is_empty() {
                rows.extend(lines(&entry.text, look, level));
                drawn.console.resize(rows.len(), None);
            } else {
                rows.append(&mut values.rows);
                drawn.console.extend(values.nodes.into_iter().map(Some));
            }
        }
    });
    let last = rows.len().saturating_sub(1);
    vec![
        field(state, TYPED, "Evaluate", "An expression of the program, then Enter"),
        Block::Buttons(vec![
            button("debug.console.clear", "Clear"),
            disabled(button("debug.console.end", "To the newest line"), at.is_none().then_some("It is in view.")),
        ]),
        rows_of(CONSOLE, "Debug console", rows, at.filter(|at| *at < last)),
    ]
}

fn problem_row(state: &State, problem: &Problem) -> Row {
    let (word, look) = match problem.severity {
        Severity::Error => ("Error", Look::Bad),
        Severity::Warning => ("Warning", Look::Busy),
        Severity::Info => ("Note", Look::Quiet),
    };
    let project = state.programs.as_ref().map(|programs| programs.project());
    let file = project.and_then(|project| problem.file.strip_prefix(project).ok()).unwrap_or(&problem.file);
    let message = cut(&problem.message.replace(['\r', '\n'], " "));
    let place = format!("  {}:{}:{}  {}", file.display(), problem.line + 1, problem.column + 1, problem.source);
    let words = vec![
        Words::new(format!("{word}  "), look),
        Words::new(message, Look::Normal),
        Words::new(place, Look::Small),
    ];
    Row { words, ..Row::default() }
}

fn shown_run(state: &State, runs: &[Arc<TaskRun>]) -> Option<Arc<TaskRun>> {
    let chosen = runs.iter().find(|run| Some(run.id()) == state.run);
    // Of a task and those before it, the one that works now.
    let works = || runs.iter().rev().find(|run| run.read(|state| state.phase == TaskPhase::Working));
    chosen.or_else(works).or(runs.iter().max_by_key(|run| run.id())).cloned()
}

fn output(state: &State, runs: &[Arc<TaskRun>], at: Option<usize>) -> Vec<Block> {
    let Some(shown) = shown_run(state, runs) else {
        return vec![Block::Text(Words::new("No task has run yet.", Look::Quiet))];
    };
    let tabs = runs.iter().map(|run| {
        let how = run.read(|now| match (&now.phase, &now.end) {
            (_, Some(TaskEnd::Code(Some(0)))) => "done".to_owned(),
            (_, Some(TaskEnd::Code(Some(code)))) => format!("exit code {code}"),
            (_, Some(TaskEnd::Code(None))) => "ended from outside".to_owned(),
            (_, Some(TaskEnd::Stopped)) => "stopped".to_owned(),
            (_, Some(TaskEnd::NotTrusted(_))) => "the folder is not trusted".to_owned(),
            (_, Some(TaskEnd::NotStarted(why))) => cut(why),
            (TaskPhase::Waiting, _) => "waits".to_owned(),
            (TaskPhase::Idle, _) => "waits for a change".to_owned(),
            (TaskPhase::Working | TaskPhase::Ended, _) => "runs".to_owned(),
        });
        let label = format!("{}: {how}", run.task().label);
        Button { on: Some(run.id() == shown.id()), ..button(format!("debug.output.show-{}", run.id()), &label) }
    });
    let ended = shown.has_ended();
    let rows = shown.read(|now| {
        let mut rows: Vec<Row> = lines(&now.command, Look::Small, 0).collect();
        rows.extend(now.output.iter().flat_map(|line| lines(&line.text, Look::Code, 0)));
        rows
    });
    let last = rows.len().saturating_sub(1);
    let mut blocks = vec![
        Block::Buttons(tabs.collect()),
        Block::Buttons(vec![
            disabled(button(format!("debug.output.stop-{}", shown.id()), "Stop"), ended.then_some("It has ended.")),
            disabled(
                button(format!("debug.output.forget-{}", shown.id()), "Take off the list"),
                (!ended).then_some("It still runs."),
            ),
            disabled(button("debug.output.end", "To the newest line"), at.is_none().then_some("It is in view.")),
        ]),
    ];
    if !ended {
        blocks.push(field(state, INPUT, "Input for the program", "A line for the program, then Enter"));
    }
    blocks.push(rows_of(OUTPUT, "Output", rows, at.filter(|at| *at < last)));
    blocks
}
