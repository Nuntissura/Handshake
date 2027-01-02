//! What is started, the buttons of the debugger, and what the program holds.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::time::SystemTime;

use handshake_code_programs::debug::{watch_node, Focus, Rule, SessionId, Step};
use handshake_code_programs::{Answer, Ask as Asked, Programs, Waiting};
use handshake_page_view::{Act, Actor, Ask, Block, Button, Card, Choice, Field, List, Look, Page, PartWaker, Row, Words};

use crate::source::{about, source_name, stopped_reason};
use crate::state::{phase, State};
use crate::values::{number, ValueRows};

pub(crate) const WHAT: &str = "debug.start.what";
const FOLDER: &str = "debug.folder.which";
const FILE: &str = "debug.file.path";
const TASK: &str = "debug.start.task";
const VALUES: &str = "debug.values.list";
const WATCHES: &str = "debug.watches.list";
const NEW_WATCH: &str = "debug.watches.new";
const CALLS: &str = "debug.calls.list";
const POINTS: &str = "debug.points.list";
const FUNCTION: &str = "debug.points.function";
const CHANGE: &str = "debug.change.v";
const CONDITION: &str = "debug.rule.condition";
const COUNT: &str = "debug.rule.count";
const MESSAGE: &str = "debug.rule.message";

const ONLY_A_PERSON: &str = "Only a person can decide this.";

pub(crate) fn button(id: impl Into<String>, label: &str) -> Button {
    let label = label.to_owned();
    Button { id: id.into(), name: label.clone(), label, ask: None, disabled: None, on: None }
}

pub(crate) fn disabled(button: Button, why: Option<&str>) -> Button {
    Button { disabled: why.map(str::to_owned), ..button }
}

fn text(text: impl Into<String>, look: Look) -> Block {
    Block::Text(Words::new(text, look))
}

fn heading(words: &str) -> Block {
    Block::Heading(Words::new(words, Look::Normal))
}

fn field(state: &State, id: &str, name: &str, hint: &str) -> Block {
    let value = state.text(id).to_owned();
    Block::Field(Field { id: id.to_owned(), name: name.to_owned(), value, hint: hint.to_owned(), error: None })
}

fn list(id: &str, name: &str, rows: Vec<Row>, selected: Option<usize>, most: usize) -> Block {
    let rows = Rc::new(rows);
    Block::List(List {
        id: id.to_owned(),
        name: name.to_owned(),
        rows: rows.len(),
        selected,
        shown: rows.len().clamp(1, most),
        field: None,
        row: Rc::new(move |at| rows.get(at).cloned().unwrap_or_default()),
    })
}

/// What a row of the call stack stands for.
#[derive(Clone, Copy)]
enum Call {
    Thread(i64),
    Frame(Focus),
    More(i64),
}

/// What the rows of the last drawing stand for.
#[derive(Default)]
struct Drawn {
    values: Vec<String>,
    watches: Vec<String>,
    calls: Vec<Call>,
    points: Vec<Point>,
}

#[derive(Clone, Copy)]
enum Point {
    Line(u64),
    Function(u64),
}

pub(crate) struct SteerPage {
    state: Rc<RefCell<State>>,
    drawn: RefCell<Drawn>,
}

impl SteerPage {
    pub fn new(state: Rc<RefCell<State>>) -> Self {
        Self { state, drawn: RefCell::default() }
    }
}

impl Page for SteerPage {
    fn started(&mut self, waker: PartWaker) {
        self.state.borrow_mut().started(waker);
    }

    fn update(&mut self) {
        self.state.borrow_mut().follow_window();
    }

    fn blocks(&self) -> Vec<Block> {
        let state = self.state.borrow();
        let mut drawn = self.drawn.borrow_mut();
        let mut blocks = vec![heading("Run and debug")];
        if !state.is_signed_in() {
            blocks.push(text("Sign in to run and debug programs.", Look::Normal));
            return blocks;
        }
        let Some(programs) = &state.programs else {
            blocks.push(text("Open the folder of a project to run and debug its programs.", Look::Normal));
            return blocks;
        };
        if state.folders.len() > 1 {
            let options = state.folders.iter().map(|folder| folder.display().to_string()).collect();
            let chosen = state.folders.iter().position(|folder| folder == programs.project()).unwrap_or(0);
            let name = "Folder to run and debug".to_owned();
            blocks.push(Block::Choice(Choice { id: FOLDER.to_owned(), name, options, chosen }));
        }
        for why in programs.told() {
            blocks.push(Block::Message { id: format!("debug.told.m{}", number(&why)), words: Words::new(why, Look::Bad) });
        }
        if !programs.told().is_empty() {
            blocks.push(Block::Buttons(vec![button("debug.told.clear", "Clear these messages")]));
        }
        blocks.extend(programs.asks().iter().map(|waiting| question(&state, waiting)));
        blocks.extend(left(programs));
        blocks.extend(start(&state, programs));
        blocks.extend(sessions(&state, programs));
        blocks.extend(values(&state, programs, &mut drawn));
        blocks.extend(points(&state, programs, &mut drawn));
        blocks
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        let mut state = self.state.borrow_mut();
        let drawn = self.drawn.borrow();
        match act {
            Act::Type(id, value) => match id.strip_prefix(CHANGE) {
                Some(wanted) => change(&state, &drawn, wanted, value),
                None => {
                    state.typed.insert(id, value.into());
                    Ok(())
                }
            },
            Act::Choose(id, _) if id == FOLDER && by != Actor::Person => Err(ONLY_A_PERSON.to_owned()),
            Act::Choose(id, option) if id == FOLDER => {
                state.open_folder(option);
                Ok(())
            }
            Act::Choose(id, option) => {
                state.chosen.insert(id, option);
                Ok(())
            }
            Act::Enter(id) => entered(&mut state, &id, by),
            Act::Press(id) => press(&mut state, &id, by),
            Act::Pick(id, row) => pick(&mut state, &drawn, &id, row),
            Act::Tick(id, row, on) if id == POINTS => {
                let Some(point) = drawn.points.get(row) else { return Ok(()) };
                let (Point::Line(point) | Point::Function(point)) = *point;
                state.programs()?.debugger().change_breakpoints(|points| points.set_enabled(point, on));
                Ok(())
            }
            Act::Switch(id, on) => exception(&state, &id, on),
            _ => Ok(()),
        }
    }
}

fn question(state: &State, waiting: &Waiting) -> Block {
    let id = |name: &str| format!("debug.ask.{name}-{}", waiting.id);
    let buttons = |yes: &str, no: &str| Block::Buttons(vec![button(id("yes"), yes), button(id("no"), no)]);
    let (name, blocks) = match &waiting.ask {
        Asked::Trust(folder) => (
            "Do you trust this folder?",
            vec![
                text(folder.display().to_string(), Look::Code),
                text(
                    "Running, debugging and building start programs of this project. They can do everything that you can \
                     do on this computer. Nothing of it starts until you say yes.",
                    Look::Normal,
                ),
                buttons("I trust this folder", "Not now"),
            ],
        ),
        Asked::Text { question, start, hidden } => {
            let answer = id("text");
            let value = state.typed.get(&answer).map_or(start.as_str(), |typed| typed.as_str()).to_owned();
            let field = Field { id: answer, name: question.clone(), value, hint: String::new(), error: None };
            let field = if *hidden { Block::Secret(field) } else { Block::Field(field) };
            (question.as_str(), vec![field, buttons("OK", "Cancel")])
        }
        Asked::Choice { question, options } => {
            let answer = id("choice");
            let chosen = state.choice(&answer);
            let options = options.iter().map(|(label, _)| label.clone()).collect();
            let choice = Choice { id: answer, name: question.clone(), options, chosen };
            (question.as_str(), vec![Block::Choice(choice), buttons("OK", "Cancel")])
        }
        Asked::Attach(attach) => {
            let path = attach.process.path.as_ref().map_or("an unknown program".to_owned(), |path| path.display().to_string());
            let port = attach.port.map(|port| format!(", which waits on port {port}")).unwrap_or_default();
            let about = format!("Id {}, started {} ago{port}", attach.process.id, ago(attach.process.started_at()));
            (
                "May the debugger connect to this program?",
                vec![
                    text(path, Look::Code),
                    text(about, Look::Normal),
                    text(
                        format!("{} asks for it. The debugger can read and change everything in this program.", attach.name),
                        Look::Normal,
                    ),
                    buttons("Connect", "No"),
                ],
            )
        }
        Asked::StartAnyway(why) => (
            "The task before the start failed. Start all the same?",
            vec![text(why.as_str(), Look::Bad), buttons("Start all the same", "No")],
        ),
    };
    let mut all = vec![text(name, Look::Strong)];
    all.extend(blocks);
    Block::Card(Card { id: id("card"), name: name.to_owned(), value: String::new(), blocks: all })
}

fn ago(time: SystemTime) -> String {
    let seconds = time.elapsed().unwrap_or_default().as_secs();
    match seconds {
        0..=119 => format!("{seconds} seconds"),
        120..=7199 => format!("{} minutes", seconds / 60),
        7200..=172_799 => format!("{} hours", seconds / 3600),
        _ => format!("{} days", seconds / 86_400),
    }
}

/// Programs that outlived a crash of Handshake.
fn left(programs: &Programs) -> Option<Block> {
    let left = programs.left();
    if left.is_empty() {
        return None;
    }
    let name = "These programs still run since Handshake crashed";
    let mut blocks = vec![text(name, Look::Strong)];
    for one in left {
        let path = one.process.path.as_ref().map_or("An unknown program".to_owned(), |path| path.display().to_string());
        blocks.push(text(path, Look::Code));
        let about = format!("Id {}, started {} ago", one.process.id, ago(one.process.started_at()));
        blocks.push(text(about, Look::Small));
        blocks.push(Block::Buttons(vec![button(format!("debug.left.end-{}", one.process.id), "End it")]));
    }
    Some(Block::Card(Card { id: "debug.left.card".to_owned(), name: name.to_owned(), value: String::new(), blocks }))
}

fn start(state: &State, programs: &Programs) -> Vec<Block> {
    let offer = programs.offer();
    let mut options = vec!["The file that is open".to_owned()];
    options.extend(offer.configurations.iter().cloned());
    let chosen = state.choice(WHAT).min(options.len() - 1);
    let no_file = state.file().is_none().then_some("Open a file first.");
    let nothing = if chosen == 0 { no_file } else { None };
    let tasks: Vec<_> = offer.tasks.iter().map(|(label, source)| format!("{label}  ({source})")).collect();
    let mut blocks = vec![
        Block::Choice(Choice { id: WHAT.to_owned(), name: "What to start".to_owned(), options, chosen }),
        Block::Buttons(vec![
            disabled(button("debug.start.debug", "Debug (F5)"), nothing),
            disabled(button("debug.start.run", "Run without debugger (Ctrl+F5)"), nothing),
            disabled(button("debug.file.run", "Run this file"), no_file),
        ]),
        field(state, FILE, "Open a file", "Its path in the folder, then Enter"),
    ];
    if !tasks.is_empty() {
        let chosen = state.choice(TASK).min(tasks.len() - 1);
        blocks.push(Block::Choice(Choice { id: TASK.to_owned(), name: "Task".to_owned(), options: tasks, chosen }));
    }
    let no_task = offer.tasks.is_empty().then_some("This folder has no tasks.");
    let no_build = offer.build.is_none().then_some("No task is marked as the one that builds.");
    blocks.push(Block::Buttons(vec![
        disabled(button("debug.start.run-task", "Run this task"), no_task),
        disabled(button("debug.start.build", "Build (Ctrl+Shift+B)"), no_build),
        button("debug.start.read", "Read tasks.json and launch.json again"),
    ]));
    blocks.extend(offer.problems.into_iter().map(|why| text(why, Look::Bad)));
    // Building can take long before the program itself is in the list below.
    let busy = programs.tasks().runs().into_iter().filter(|run| !run.has_ended());
    blocks.extend(busy.map(|run| text(format!("{} runs", run.task().label), Look::Busy)));
    blocks
}

fn sessions(state: &State, programs: &Programs) -> Vec<Block> {
    let all = programs.debugger().sessions();
    if all.is_empty() {
        return Vec::new();
    }
    let focused = programs.debugger().focused();
    let mut blocks = vec![heading("Running")];
    let tabs = all.iter().map(|session| Button {
        on: Some(focused.as_ref().is_some_and(|focused| focused.id() == session.id())),
        ..button(format!("debug.session.show-{}", session.id().0), &format!("{}: {}", session.request().name, phase(session)))
    });
    blocks.push(Block::Buttons(tabs.collect()));
    let Some(session) = focused else { return blocks };
    let stands = stopped_reason(state);
    let ended = session.has_ended().then_some("The program has ended.");
    let runs = ended.or(stands.is_none().then_some("The program is standing still already."));
    let mut buttons = vec![
        disabled(button("debug.step.go", "Go on (F5)"), stands),
        disabled(button("debug.step.pause", "Pause"), runs),
        disabled(button("debug.step.over", "Step over (F10)"), stands),
        disabled(button("debug.step.into", "Step into (F11)"), stands),
        disabled(button("debug.step.out", "Step out (Shift+F11)"), stands),
    ];
    if session.read(|state| state.can.supports_step_back) {
        buttons.push(disabled(button("debug.step.back", "Step back"), stands));
    }
    buttons.push(button("debug.step.restart", "Start again (Ctrl+Shift+F5)"));
    buttons.push(disabled(button("debug.step.stop", "Stop (Shift+F5)"), ended));
    buttons.push(disabled(button("debug.step.forget", "Take off the list"), ended.is_none().then_some("It still runs.")));
    blocks.push(Block::Buttons(buttons));
    session.read(|state| {
        if let Some(exception) = &state.exception {
            let details = exception.details.as_ref().and_then(|details| details.message.clone());
            let why = exception.description.clone().or(details).unwrap_or_default();
            blocks.push(text(format!("{}: {why}", exception.exception_id), Look::Bad));
        }
        let work = state.progress.values().map(|progress| {
            text(format!("{} {}", progress.title, progress.message.as_deref().unwrap_or_default()), Look::Small)
        });
        blocks.extend(work);
    });
    blocks
}

fn values(state: &State, programs: &Programs, drawn: &mut Drawn) -> Vec<Block> {
    let session = programs.debugger().focused();
    let mut blocks = Vec::new();
    (drawn.values, drawn.calls) = Default::default();
    if let Some(session) = session.as_ref().filter(|session| !session.has_ended()) {
        session.read(|now| {
            let can = now.can.supports_set_variable || now.can.supports_set_expression;
            let change = (now.is_stopped() && can).then_some(CHANGE);
            let mut all = ValueRows::default();
            now.scopes.iter().for_each(|scope| all.add(now, scope, 0, change));
            blocks.push(heading("Variables"));
            if all.rows.is_empty() {
                blocks.push(text("They are shown when the program stands still.", Look::Quiet));
            } else {
                if !now.is_stopped() {
                    blocks.push(text("As they were at the last stop.", Look::Quiet));
                }
                blocks.push(list(VALUES, "Variables", all.rows, None, 14));
            }
            drawn.values = all.nodes;
            let (rows, selected) = calls(now, &mut drawn.calls);
            if !rows.is_empty() {
                blocks.push(heading("Call stack"));
                blocks.push(list(CALLS, "Call stack", rows, selected, 10));
            }
        });
    }
    blocks.push(heading("Watches"));
    drawn.watches.clear();
    let mut rows = Vec::new();
    for watch in programs.debugger().watches() {
        let node = watch_node(watch.id);
        let remove = Button { name: format!("Remove {}", watch.expression), ..button(format!("debug.watches.remove-{}", watch.id), "Remove") };
        let mut all = ValueRows::default();
        if let Some(session) = &session {
            session.read(|now| all.add(now, &node, 0, None));
        }
        if all.rows.is_empty() {
            all.rows.push(Row { words: vec![Words::new(format!("   {}", watch.expression), Look::Normal)], ..Row::default() });
            all.nodes.push(node);
        }
        all.rows[0].button = Some(remove);
        rows.append(&mut all.rows);
        drawn.watches.append(&mut all.nodes);
    }
    if !rows.is_empty() {
        blocks.push(list(WATCHES, "Watches", rows, None, 10));
    }
    blocks.push(field(state, NEW_WATCH, "Watch an expression", "An expression to watch, then Enter"));
    blocks
}

fn calls(now: &handshake_code_programs::debug::SessionState, drawn: &mut Vec<Call>) -> (Vec<Row>, Option<usize>) {
    let (mut rows, mut selected) = (Vec::new(), None);
    for thread in &now.threads {
        let about = match &thread.stop {
            Some(stop) => stop.description.as_ref().unwrap_or(&stop.reason).as_str(),
            None => "runs",
        };
        let words = vec![Words::new(thread.name.as_str(), Look::Strong), Words::new(format!("  {about}"), Look::Small)];
        rows.push(Row { words, ..Row::default() });
        drawn.push(Call::Thread(thread.id));
        if let Some(why) = &thread.failure {
            rows.push(Row { words: vec![Words::new(why.as_str(), Look::Bad)], level: 1, ..Row::default() });
            drawn.push(Call::Thread(thread.id));
        }
        // The stack of a thread that runs is an old one.
        for (depth, frame) in thread.frames.iter().enumerate().filter(|_| thread.stop.is_some()) {
            if now.focus.is_some_and(|focus| focus.thread == thread.id && focus.depth == depth) {
                selected = Some(rows.len());
            }
            let name = frame.source.as_ref().map(source_name).unwrap_or_default();
            let place = frame.line.map(|line| format!("  {name}:{}", line + 1)).unwrap_or_default();
            let look = if frame.subtle { Look::Quiet } else { Look::Normal };
            let words = vec![Words::new(frame.name.as_str(), look), Words::new(place, Look::Small)];
            rows.push(Row { words, level: 1, ..Row::default() });
            drawn.push(Call::Frame(Focus { thread: thread.id, depth }));
        }
        if thread.more_frames && thread.stop.is_some() {
            rows.push(Row { words: vec![Words::new("More calls\u{2026}", Look::Quiet)], level: 1, ..Row::default() });
            drawn.push(Call::More(thread.id));
        }
    }
    (rows, selected)
}

fn points(state: &State, programs: &Programs, drawn: &mut Drawn) -> Vec<Block> {
    drawn.points.clear();
    let mut blocks = vec![heading("Breakpoints")];
    let adapter = programs.debugger().focused().map(|session| session.request().adapter.clone());
    programs.debugger().breakpoints(|points| {
        let mut rows = Vec::new();
        for point in points.lines() {
            let file = point.file.strip_prefix(programs.project()).unwrap_or(&point.file);
            let (words, look) = about(point, &points.mark(point));
            let place = format!("{}:{}", file.display(), points.shown_line(point) + 1);
            let change = Button { name: format!("Change the breakpoint {place}"), ..button(format!("debug.points.change-{}", point.id), "Change") };
            rows.push(Row {
                words: vec![Words::new(place, Look::Normal), Words::new(format!("  {words}"), look)],
                tick: Some(point.enabled),
                button: Some(change),
                ..Row::default()
            });
            drawn.points.push(Point::Line(point.id));
        }
        for point in points.functions() {
            let remove = button(format!("debug.points.remove-{}", point.id), "Remove");
            let words = vec![Words::new(format!("Function {}", point.name), Look::Normal)];
            rows.push(Row { words, tick: Some(point.enabled), button: Some(remove), ..Row::default() });
            drawn.points.push(Point::Function(point.id));
        }
        let empty = rows.is_empty();
        if empty {
            blocks.push(text("Tick a line of the source, or press F9 on it.", Look::Quiet));
        } else {
            blocks.push(list(POINTS, "Breakpoints. The box turns one on or off", rows, None, 8));
        }
        let changed = state.rule_of.and_then(|id| points.lines().find(|point| point.id == id));
        if let Some(point) = changed {
            let name = format!("The breakpoint in line {}", points.shown_line(point) + 1);
            blocks.push(Block::Card(Card {
                id: "debug.rule.card".to_owned(),
                name: name.clone(),
                value: String::new(),
                blocks: vec![
                    text(name, Look::Strong),
                    text("It stops only when this is true:", Look::Normal),
                    field(state, CONDITION, "Condition", "An expression of the program, such as i > 10"),
                    text("It stops at this hit:", Look::Normal),
                    field(state, COUNT, "Hit count", "A number, such as 5"),
                    text("It writes this to the console and does not stop:", Look::Normal),
                    field(state, MESSAGE, "Message", "A text; {expression} is filled in"),
                    Block::Buttons(vec![
                        button("debug.rule.keep", "OK"),
                        button("debug.rule.cancel", "Cancel"),
                        button(format!("debug.points.remove-{}", point.id), "Remove the breakpoint"),
                    ]),
                ],
            }));
        }
        blocks.push(field(state, FUNCTION, "Stop at a function", "The name of a function, then Enter"));
        if !empty {
            let all = if points.active() { "Turn all off" } else { "Turn all on" };
            let sure = Some(Ask::Yes("Remove all breakpoints?".to_owned()));
            blocks.push(Block::Buttons(vec![
                button("debug.points.all", all),
                Button { ask: sure, ..button("debug.points.clear", "Remove all") },
            ]));
        }
        for filter in adapter.iter().flat_map(|adapter| points.exceptions(adapter)) {
            let (id, name) = (format!("debug.exception.f{}", number(&filter.filter)), format!("Stop at: {}", filter.label));
            blocks.push(Block::Switch { id, name, on: filter.enabled });
        }
    });
    blocks
}

fn change(state: &State, drawn: &Drawn, wanted: &str, value: String) -> Result<(), String> {
    let node = drawn.values.iter().find(|node| number(node) == wanted).ok_or("This value is not shown any more.")?;
    state.programs()?.set_value(node.clone(), value);
    Ok(())
}

fn entered(state: &mut State, id: &str, by: Actor) -> Result<(), String> {
    // First: the answer can be a secret, of which no copy is made.
    if let Some(number) = id.strip_prefix("debug.ask.text-") {
        return press(state, &format!("debug.ask.yes-{number}"), by);
    }
    let typed = state.text(id).trim().to_owned();
    match id {
        FILE if typed.trim().is_empty() => Ok(()),
        FILE => state.show_file(Path::new(&typed), 0),
        NEW_WATCH if !typed.is_empty() => {
            state.programs()?.debugger().add_watch(&typed);
            state.typed.remove(id);
            Ok(())
        }
        FUNCTION if !typed.is_empty() => {
            state.programs()?.debugger().change_breakpoints(|points| points.add_function(&typed));
            state.typed.remove(id);
            Ok(())
        }
        CONDITION | COUNT | MESSAGE => press(state, "debug.rule.keep", by),
        _ => Ok(()),
    }
}

fn pick(state: &mut State, drawn: &Drawn, id: &str, row: usize) -> Result<(), String> {
    match id {
        VALUES | WATCHES => {
            let nodes = if id == VALUES { &drawn.values } else { &drawn.watches };
            if let (Some(node), Ok(session)) = (nodes.get(row), state.session()) {
                toggle(&session, node);
            }
        }
        CALLS => {
            let session = state.session()?;
            match drawn.calls.get(row) {
                Some(Call::Thread(thread)) => session.focus(Focus { thread: *thread, depth: 0 }),
                Some(Call::More(thread)) => session.more_frames(*thread),
                Some(Call::Frame(focus)) => {
                    session.focus(*focus);
                    let place = session.read(|now| {
                        let frame = now.thread(focus.thread)?.frames.get(focus.depth)?;
                        Some((frame.source.clone()?, frame.line?))
                    });
                    if let Some((source, line)) = place {
                        state.show_source(&session, &source, line);
                    }
                }
                None => {}
            }
        }
        POINTS => {
            let Some(Point::Line(wanted)) = drawn.points.get(row).copied() else { return Ok(()) };
            let place = state.programs()?.debugger().breakpoints(|points| {
                let point = points.lines().find(|point| point.id == wanted)?;
                Some((point.file.clone(), points.shown_line(point)))
            });
            if let Some((file, line)) = place {
                state.show_file(&file, line)?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub(crate) fn toggle(session: &std::sync::Arc<handshake_code_programs::debug::Session>, node: &str) {
    use handshake_code_programs::debug::Children;
    let open = session.read(|now| now.values.get(node).is_some_and(|node| matches!(node.children, Children::Open(_))));
    if open {
        session.close(node);
    } else {
        session.open(node);
    }
}

fn exception(state: &State, id: &str, on: bool) -> Result<(), String> {
    let adapter = state.session()?.request().adapter.clone();
    state.programs()?.debugger().change_breakpoints(|points| {
        let known = points.exceptions(&adapter).iter().find(|filter| id == format!("debug.exception.f{}", number(&filter.filter)));
        if let Some((filter, condition)) = known.map(|filter| (filter.filter.clone(), filter.condition.clone())) {
            points.set_exception(&adapter, &filter, on, condition);
        }
    });
    Ok(())
}

fn press(state: &mut State, id: &str, by: Actor) -> Result<(), String> {
    if let Some((name, number)) = id.rsplit_once('-').and_then(|(name, number)| Some((name, number.parse::<u64>().ok()?))) {
        return press_numbered(state, name, number, by);
    }
    match id {
        "debug.told.clear" => {
            state.programs()?.clear_told();
            Ok(())
        }
        "debug.start.debug" => state.start(true, by),
        "debug.start.run" => state.start(false, by),
        "debug.file.run" => {
            let what = state.this_file()?;
            state.programs()?.start(what, false, by);
            (state.results, state.run) = (crate::state::Results::Tasks, None);
            Ok(())
        }
        "debug.start.run-task" => {
            let tasks = state.programs()?.offer().tasks;
            let at = state.choice(TASK).min(tasks.len().saturating_sub(1));
            let (label, _) = tasks.into_iter().nth(at).ok_or("This folder has no tasks.")?;
            state.run_task(label, by)
        }
        "debug.start.build" => state.build(by),
        "debug.start.read" => {
            state.programs()?.read_again();
            Ok(())
        }
        "debug.step.over" => state.step(Step::Over),
        "debug.step.into" => state.step(Step::Into),
        "debug.step.out" => state.step(Step::Out),
        "debug.step.back" => state.step(Step::Back),
        "debug.step.go" | "debug.step.pause" | "debug.step.stop" | "debug.step.restart" | "debug.step.forget" => {
            let session = state.session()?;
            match id {
                "debug.step.go" => session.resume(),
                "debug.step.pause" => session.pause(),
                "debug.step.stop" => session.stop(),
                "debug.step.restart" => session.restart(),
                _ => state.programs()?.debugger().forget(session.id()),
            }
            Ok(())
        }
        "debug.points.all" | "debug.points.clear" => {
            state.programs()?.debugger().change_breakpoints(|points| {
                if id == "debug.points.clear" {
                    points.remove_all();
                } else {
                    points.set_active(!points.active());
                }
            });
            Ok(())
        }
        "debug.rule.cancel" => {
            state.rule_of = None;
            Ok(())
        }
        "debug.rule.keep" => {
            let Some(id) = state.rule_of.take() else { return Ok(()) };
            let text = |field: &str| Some(state.text(field).trim().to_owned()).filter(|text| !text.is_empty());
            let (condition, hit_count, log_message) = (text(CONDITION), text(COUNT), text(MESSAGE));
            state.programs()?.debugger().change_breakpoints(|points| {
                let wait_for = points.lines().find(|point| point.id == id).and_then(|point| point.rule.wait_for);
                points.set_rule(id, Rule { condition, hit_count, log_message, wait_for });
            });
            Ok(())
        }
        _ => Ok(()),
    }
}

fn press_numbered(state: &mut State, name: &str, number: u64, by: Actor) -> Result<(), String> {
    match name {
        "debug.ask.yes" | "debug.ask.no" => {
            if by != Actor::Person {
                return Err(ONLY_A_PERSON.to_owned());
            }
            // Taken out, not copied; what is not sent is wiped.
            let typed = state.typed.remove(&format!("debug.ask.text-{number}"));
            let programs = state.programs()?;
            let Some(waiting) = programs.asks().into_iter().find(|waiting| waiting.id == number) else { return Ok(()) };
            let answer = match waiting.ask {
                _ if name == "debug.ask.no" => Answer::No,
                Asked::Text { start, .. } => {
                    Answer::Text(typed.map_or(start, |mut typed| std::mem::take(&mut *typed)))
                }
                Asked::Choice { options, .. } => {
                    let at = state.choice(&format!("debug.ask.choice-{number}"));
                    Answer::Text(options.into_iter().nth(at).ok_or("There is nothing to choose.")?.1)
                }
                Asked::Trust(_) | Asked::Attach(_) | Asked::StartAnyway(_) => Answer::Yes,
            };
            programs.answer(number, answer);
        }
        "debug.left.end" => {
            if by != Actor::Person {
                return Err(ONLY_A_PERSON.to_owned());
            }
            state.programs()?.end_left(number as u32);
        }
        "debug.session.show" => state.programs()?.debugger().focus(SessionId(number)),
        "debug.watches.remove" => state.programs()?.debugger().remove_watch(number),
        "debug.points.remove" => {
            state.rule_of = state.rule_of.filter(|id| *id != number);
            state.programs()?.debugger().change_breakpoints(|points| points.remove(number));
        }
        "debug.points.change" => {
            let rule = state.programs()?.debugger().breakpoints(|points| {
                points.lines().find(|point| point.id == number).map(|point| point.rule.clone())
            });
            let Some(rule) = rule else { return Ok(()) };
            for (field, value) in [(CONDITION, rule.condition), (COUNT, rule.hit_count), (MESSAGE, rule.log_message)] {
                state.typed.insert(field.to_owned(), value.unwrap_or_default().into());
            }
            state.rule_of = Some(number);
        }
        _ => {}
    }
    Ok(())
}
