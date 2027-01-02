use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::line_map::LineMap;
use crate::protocol::{Capabilities, WireBreakpoint};
use crate::SessionId;

/// The filter of CodeLLDB for a panic. On Windows CodeLLDB 1.12.3 sets its breakpoint for it where a panic does not come
/// by, so there [`Breakpoints::request_for_functions`] adds the function that every `panic!` goes through.
const RUST_PANIC: &str = "rust_panic";

/// Stays the same for the life of the breakpoint, also after a restart of Handshake.
pub type BreakpointId = u64;

/// A breakpoint in a file. Lines and columns start at 0, as in the editor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineBreakpoint {
    pub id: BreakpointId,
    pub file: PathBuf,
    pub line: usize,
    /// Set for a breakpoint inside a line.
    pub column: Option<usize>,
    pub enabled: bool,
    #[serde(flatten)]
    pub rule: Rule,
}

/// When a breakpoint stops, and what it does then.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rule {
    /// An expression in the language of the program.
    pub condition: Option<String>,
    /// How often it must be reached, such as `5` or `>= 3`; the debugger decides what it accepts.
    pub hit_count: Option<String>,
    /// Write this to the debug console instead of stopping. `{expression}` is filled in.
    pub log_message: Option<String>,
    /// Sleeps until that breakpoint has stopped the program.
    pub wait_for: Option<BreakpointId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionBreakpoint {
    pub id: BreakpointId,
    pub name: String,
    pub enabled: bool,
    pub condition: Option<String>,
    pub hit_count: Option<String>,
}

/// Stops when a value in memory is used. It lives as long as its session: the next run has other addresses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataBreakpoint {
    pub id: BreakpointId,
    pub session: SessionId,
    pub description: String,
    pub enabled: bool,
    pub(crate) data_id: String,
    /// `read`, `write` or `readWrite`.
    pub access: Option<String>,
}

/// Stops at one machine instruction. It lives as long as its session, like its address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstructionBreakpoint {
    pub id: BreakpointId,
    pub session: SessionId,
    pub address: u64,
    pub enabled: bool,
}

/// A kind of exception on which the debugger can stop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExceptionFilter {
    pub filter: String,
    pub label: String,
    pub description: Option<String>,
    pub enabled: bool,
    pub supports_condition: bool,
    pub condition: Option<String>,
}

/// What the debugger of one session made of a breakpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bound {
    /// It is in the running program.
    pub verified: bool,
    pub message: Option<String>,
    /// Where it really is, when the debugger moved it.
    pub line: Option<usize>,
    adapter_id: Option<i64>,
}

/// How a screen draws a breakpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mark {
    /// Nothing is being debugged, or the debugger has it.
    Ready,
    Off,
    /// It sleeps until another breakpoint was hit.
    Waiting,
    /// A debugger runs, but does not have it: why, if it said so.
    NotBound(Option<String>),
}

/// All breakpoints of the person. Save it with serde and hand it over again at the next start.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Breakpoints {
    lines: Vec<LineBreakpoint>,
    functions: Vec<FunctionBreakpoint>,
    /// By the type of the debugger, such as `lldb`.
    exceptions: BTreeMap<String, Vec<ExceptionFilter>>,
    active: bool,
    last_id: BreakpointId,
    #[serde(skip)]
    data: Vec<DataBreakpoint>,
    #[serde(skip)]
    instructions: Vec<InstructionBreakpoint>,
    /// One-time breakpoints of "run to this line", with the session they are for.
    #[serde(skip)]
    once: HashMap<BreakpointId, SessionId>,
    #[serde(skip)]
    bound: HashMap<(SessionId, BreakpointId), Bound>,
    /// Breakpoints that were hit, for those that wait for them.
    #[serde(skip)]
    hit: HashSet<(SessionId, BreakpointId)>,
    #[serde(skip)]
    changes: Changes,
}

/// What a running debugger has to be told.
#[derive(Debug, Clone, Default)]
pub(crate) struct Changes {
    pub files: BTreeSet<PathBuf>,
    pub functions: bool,
    pub data: bool,
    pub instructions: bool,
    pub exceptions: bool,
}

impl Changes {
    pub(crate) fn add(&mut self, other: Self) {
        self.files.extend(other.files);
        self.functions |= other.functions;
        self.data |= other.data;
        self.instructions |= other.instructions;
        self.exceptions |= other.exceptions;
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.files.is_empty() && !self.functions && !self.data && !self.instructions && !self.exceptions
    }
}

impl Default for Breakpoints {
    fn default() -> Self {
        Self {
            lines: Vec::new(),
            functions: Vec::new(),
            exceptions: BTreeMap::new(),
            active: true,
            last_id: 0,
            data: Vec::new(),
            instructions: Vec::new(),
            once: HashMap::new(),
            bound: HashMap::new(),
            hit: HashSet::new(),
            changes: Changes::default(),
        }
    }
}

impl Breakpoints {
    /// The breakpoints of all files, without the one-time ones.
    pub fn lines(&self) -> impl Iterator<Item = &LineBreakpoint> {
        self.lines.iter().filter(|point| !self.once.contains_key(&point.id))
    }

    pub fn in_file<'a>(&'a self, file: &'a Path) -> impl Iterator<Item = &'a LineBreakpoint> {
        self.lines().filter(move |point| same_file(&point.file, file))
    }

    pub fn functions(&self) -> &[FunctionBreakpoint] {
        &self.functions
    }

    pub fn data(&self) -> &[DataBreakpoint] {
        &self.data
    }

    pub fn instructions(&self) -> &[InstructionBreakpoint] {
        &self.instructions
    }

    /// The kinds of exceptions of a debugger. Empty until that debugger ran once.
    pub fn exceptions(&self, adapter: &str) -> &[ExceptionFilter] {
        self.exceptions.get(adapter).map_or(&[], Vec::as_slice)
    }

    /// Whether breakpoints stop at all: one switch over all of them.
    pub fn active(&self) -> bool {
        self.active
    }

    pub fn bound(&self, session: SessionId, id: BreakpointId) -> Option<&Bound> {
        self.bound.get(&(session, id))
    }

    /// The line to draw it on: where a running debugger put it, or else where the person set it.
    pub fn shown_line(&self, point: &LineBreakpoint) -> usize {
        self.bounds(point.id).find(|bound| bound.verified).and_then(|bound| bound.line).unwrap_or(point.line)
    }

    pub fn mark(&self, point: &LineBreakpoint) -> Mark {
        if !self.active || !point.enabled {
            return Mark::Off;
        }
        if self.bounds(point.id).any(|bound| bound.verified) {
            return Mark::Ready;
        }
        if let Some(wait_for) = point.rule.wait_for {
            if !self.hit.iter().any(|(_, id)| *id == wait_for) {
                return Mark::Waiting;
            }
        }
        match self.bounds(point.id).next() {
            Some(bound) => Mark::NotBound(bound.message.clone()),
            None => Mark::Ready,
        }
    }

    fn bounds(&self, id: BreakpointId) -> impl Iterator<Item = &Bound> {
        self.bound.iter().filter(move |((_, point), _)| *point == id).map(|(_, bound)| bound)
    }

    /// Sets or clears the breakpoint of a whole line: what the margin of the editor reports.
    pub fn set_line(&mut self, file: &Path, line: usize, on: bool) -> Option<BreakpointId> {
        let found: Vec<_> = self
            .in_file(file)
            .filter(|point| (on && point.line == line) || (!on && (point.line == line || self.shown_line(point) == line)))
            .map(|point| (point.id, point.column))
            .collect();
        if !on {
            found.iter().for_each(|(id, _)| self.remove(*id));
            return None;
        }
        match found.iter().find(|(_, column)| column.is_none()) {
            Some((id, _)) => Some(*id),
            None => Some(self.add(file, line, None, Rule::default())),
        }
    }

    pub fn add(&mut self, file: &Path, line: usize, column: Option<usize>, rule: Rule) -> BreakpointId {
        let id = self.next_id();
        self.lines.push(LineBreakpoint { id, file: file.to_path_buf(), line, column, enabled: true, rule });
        self.changes.files.insert(file.to_path_buf());
        id
    }

    /// "Run to this line": only for this session, and gone at its next stop.
    pub(crate) fn add_once(&mut self, session: SessionId, file: &Path, line: usize) {
        let id = self.add(file, line, None, Rule::default());
        self.once.insert(id, session);
    }

    pub fn set_rule(&mut self, id: BreakpointId, mut rule: Rule) {
        // Waiting for itself would be waiting for ever.
        rule.wait_for = rule.wait_for.filter(|other| *other != id);
        if let Some(point) = self.lines.iter_mut().find(|point| point.id == id) {
            point.rule = rule;
            self.changes.files.insert(point.file.clone());
        }
    }

    pub fn add_function(&mut self, name: &str) -> BreakpointId {
        let id = self.next_id();
        let point = FunctionBreakpoint { id, name: name.to_owned(), enabled: true, condition: None, hit_count: None };
        self.functions.push(point);
        self.changes.functions = true;
        id
    }

    pub fn change_function(&mut self, id: BreakpointId, change: impl FnOnce(&mut FunctionBreakpoint)) {
        if let Some(point) = self.functions.iter_mut().find(|point| point.id == id) {
            change(point);
            point.id = id;
            self.changes.functions = true;
        }
    }

    pub(crate) fn add_data(&mut self, session: SessionId, data_id: String, description: String, access: Option<String>) {
        let id = self.next_id();
        self.data.push(DataBreakpoint { id, session, description, enabled: true, data_id, access });
        self.changes.data = true;
    }

    /// Sets or clears the breakpoint of a line of the disassembly.
    pub fn set_instruction(&mut self, session: SessionId, address: u64, on: bool) {
        let found = self.instructions.iter().find(|point| (point.session, point.address) == (session, address)).map(|point| point.id);
        match (found, on) {
            (Some(id), false) => self.remove(id),
            (None, true) => {
                let id = self.next_id();
                self.instructions.push(InstructionBreakpoint { id, session, address, enabled: true });
                self.changes.instructions = true;
            }
            _ => {}
        }
    }

    /// Removes a breakpoint of any kind.
    pub fn remove(&mut self, id: BreakpointId) {
        if let Some(index) = self.lines.iter().position(|point| point.id == id) {
            self.changes.files.insert(self.lines.remove(index).file);
            for point in &mut self.lines {
                if point.rule.wait_for == Some(id) {
                    point.rule.wait_for = None;
                    self.changes.files.insert(point.file.clone());
                }
            }
        }
        let (functions, data, instructions) = (self.functions.len(), self.data.len(), self.instructions.len());
        self.functions.retain(|point| point.id != id);
        self.data.retain(|point| point.id != id);
        self.instructions.retain(|point| point.id != id);
        self.changes.functions |= functions != self.functions.len();
        self.changes.data |= data != self.data.len();
        self.changes.instructions |= instructions != self.instructions.len();
        self.once.remove(&id);
        self.bound.retain(|(_, point), _| *point != id);
        self.hit.retain(|(_, point)| *point != id);
    }

    pub fn remove_all(&mut self) {
        let lines = self.lines().map(|point| point.id);
        let others = self.functions.iter().map(|point| point.id).chain(self.data.iter().map(|point| point.id));
        let all: Vec<_> = lines.chain(others).chain(self.instructions.iter().map(|point| point.id)).collect();
        all.into_iter().for_each(|id| self.remove(id));
    }

    /// Switches one breakpoint of any kind on or off.
    pub fn set_enabled(&mut self, id: BreakpointId, enabled: bool) {
        for point in self.lines.iter_mut().filter(|point| point.id == id) {
            point.enabled = enabled;
            self.changes.files.insert(point.file.clone());
        }
        for point in self.functions.iter_mut().filter(|point| point.id == id) {
            point.enabled = enabled;
            self.changes.functions = true;
        }
        for point in self.data.iter_mut().filter(|point| point.id == id) {
            point.enabled = enabled;
            self.changes.data = true;
        }
        for point in self.instructions.iter_mut().filter(|point| point.id == id) {
            point.enabled = enabled;
            self.changes.instructions = true;
        }
    }

    pub fn set_active(&mut self, active: bool) {
        self.active = active;
        self.changes = self.everything();
    }

    pub fn set_exception(&mut self, adapter: &str, filter: &str, enabled: bool, condition: Option<String>) {
        let filters = self.exceptions.get_mut(adapter).into_iter().flatten();
        for known in filters.filter(|known| known.filter == filter) {
            known.enabled = enabled;
            known.condition = condition.clone();
            self.changes.exceptions = true;
        }
    }

    /// The text of an open file changed: its breakpoints go along. Call it for every edit, also undo and a change from
    /// outside. A running debugger hears of it after [`Self::file_saved`].
    pub fn text_changed(&mut self, file: &Path, before: &str, after: &str) {
        let ids: HashSet<_> = self.lines.iter().filter(|point| same_file(&point.file, file)).map(|point| point.id).collect();
        if ids.is_empty() || before == after {
            return;
        }
        let map = LineMap::new(before, after);
        let mut seen = HashSet::new();
        let mut gone = Vec::new();
        for point in self.lines.iter_mut().filter(|point| ids.contains(&point.id)) {
            match map.line(point.line) {
                // Two lines that became one keep one breakpoint.
                Some(line) if seen.insert((line, point.column)) => point.line = line,
                _ => gone.push(point.id),
            }
        }
        for ((_, id), bound) in &mut self.bound {
            if ids.contains(id) {
                bound.line = bound.line.and_then(|line| map.line(line));
            }
        }
        gone.into_iter().for_each(|id| self.remove(id));
    }

    /// The file is on disk as the editor shows it: running debuggers get the new places.
    pub fn file_saved(&mut self, file: &Path) {
        if self.in_file(file).next().is_some() {
            self.changes.files.insert(file.to_path_buf());
        }
    }

    pub fn file_renamed(&mut self, from: &Path, to: &Path) {
        for point in self.lines.iter_mut().filter(|point| same_file(&point.file, from)) {
            point.file = to.to_path_buf();
            self.changes.files.extend([from.to_path_buf(), to.to_path_buf()]);
        }
    }

    fn next_id(&mut self) -> BreakpointId {
        self.last_id += 1;
        self.last_id
    }

    pub(crate) fn take_changes(&mut self) -> Changes {
        std::mem::take(&mut self.changes)
    }

    /// Everything a debugger that starts has to know.
    pub(crate) fn everything(&self) -> Changes {
        Changes {
            files: self.lines.iter().map(|point| point.file.clone()).collect(),
            functions: !self.functions.is_empty(),
            data: !self.data.is_empty(),
            instructions: !self.instructions.is_empty(),
            exceptions: true,
        }
    }

    /// Takes over what a debugger offers, and keeps what the person chose before.
    pub(crate) fn offer_exceptions(&mut self, adapter: &str, can: &Capabilities) {
        let before = self.exceptions.remove(adapter).unwrap_or_default();
        let filters = can.exception_breakpoint_filters.iter().map(|info| {
            let chosen = before.iter().find(|known| known.filter == info.filter);
            ExceptionFilter {
                filter: info.filter.clone(),
                label: info.label.clone(),
                description: info.description.clone(),
                enabled: chosen.map_or(info.default, |known| known.enabled),
                supports_condition: info.supports_condition,
                condition: chosen.and_then(|known| known.condition.clone()),
            }
        });
        let mut filters: Vec<_> = filters.collect();
        // A debugger of several languages offers only those of the running program. The choice for the others stays.
        filters.extend(before.into_iter().filter(|known| {
            !can.exception_breakpoint_filters.iter().any(|info| info.filter == known.filter)
        }));
        self.exceptions.insert(adapter.to_owned(), filters);
    }

    /// The breakpoints of a file as the debugger gets them, and which ones they are.
    pub(crate) fn request_for_file(
        &mut self,
        session: SessionId,
        file: &Path,
        can: &Capabilities,
    ) -> (Vec<BreakpointId>, Vec<Value>) {
        let mut ids = Vec::new();
        let mut wire = Vec::new();
        for point in self.lines.iter().filter(|point| same_file(&point.file, file)) {
            self.bound.remove(&(session, point.id));
            let for_this_session = self.once.get(&point.id).is_none_or(|only| *only == session);
            let awake = point.rule.wait_for.is_none_or(|other| self.hit.contains(&(session, other)));
            if !self.active || !point.enabled || !for_this_session || !awake {
                continue;
            }
            // Without its rule it would stop where the person did not ask for it.
            if let Some(message) = refused_rule(&point.rule, can) {
                let bound = Bound { verified: false, message: Some(message.to_owned()), line: None, adapter_id: None };
                self.bound.insert((session, point.id), bound);
                continue;
            }
            ids.push(point.id);
            wire.push(without_nulls(json!({
                "line": point.line + 1,
                "column": point.column.map(|column| column + 1),
                "condition": point.rule.condition,
                "hitCondition": point.rule.hit_count,
                "logMessage": point.rule.log_message,
            })));
        }
        (ids, wire)
    }

    /// There can be more in the request than ids: what Handshake adds itself stands at the end.
    pub(crate) fn request_for_functions(&self, adapter: &str, can: &Capabilities) -> (Vec<BreakpointId>, Vec<Value>) {
        let (ids, mut wire): (Vec<_>, Vec<_>) = self.functions
            .iter()
            .filter(|point| self.active && point.enabled)
            .filter(|point| {
                let rule = Rule {
                    condition: point.condition.clone(),
                    hit_count: point.hit_count.clone(),
                    ..Rule::default()
                };
                refused_rule(&rule, can).is_none()
            })
            .map(|point| {
                let wire = json!({ "name": point.name, "condition": point.condition, "hitCondition": point.hit_count });
                (point.id, without_nulls(wire))
            })
            .unzip();
        let offered = can.exception_breakpoint_filters.iter().any(|info| info.filter == RUST_PANIC);
        let panic = self.exceptions(adapter).iter().find(|known| known.filter == RUST_PANIC && known.enabled);
        if let Some(panic) = panic.filter(|_| cfg!(windows) && self.active && offered) {
            wire.push(without_nulls(json!({ "name": "core::panicking::panic_fmt", "condition": panic.condition })));
        }
        (ids, wire)
    }

    pub(crate) fn request_for_data(&self, session: SessionId) -> (Vec<BreakpointId>, Vec<Value>) {
        self.data
            .iter()
            .filter(|point| self.active && point.enabled && point.session == session)
            .map(|point| (point.id, without_nulls(json!({ "dataId": point.data_id, "accessType": point.access }))))
            .unzip()
    }

    pub(crate) fn request_for_instructions(&self, session: SessionId) -> (Vec<BreakpointId>, Vec<Value>) {
        self.instructions
            .iter()
            .filter(|point| self.active && point.enabled && point.session == session)
            .map(|point| (point.id, json!({ "instructionReference": format!("{:#x}", point.address) })))
            .unzip()
    }

    pub(crate) fn request_for_exceptions(&self, adapter: &str, can: &Capabilities) -> Value {
        let on = || self.exceptions(adapter).iter().filter(|filter| self.active && filter.enabled);
        if !can.supports_exception_filter_options {
            return json!({ "filters": on().map(|filter| &filter.filter).collect::<Vec<_>>() });
        }
        let options = on().map(|filter| {
            let condition = filter.condition.as_ref().filter(|_| filter.supports_condition);
            without_nulls(json!({ "filterId": filter.filter, "condition": condition }))
        });
        json!({ "filters": [], "filterOptions": options.collect::<Vec<_>>() })
    }

    /// The answer of the debugger, in the order of the request.
    pub(crate) fn answered(&mut self, session: SessionId, ids: &[BreakpointId], answers: Vec<WireBreakpoint>) {
        for (id, answer) in ids.iter().zip(answers) {
            self.bound.insert((session, *id), Bound::from(answer));
        }
    }

    /// The debugger refused the whole request.
    pub(crate) fn refused(&mut self, session: SessionId, ids: &[BreakpointId], message: &str) {
        for id in ids {
            let bound = Bound { verified: false, message: Some(message.to_owned()), line: None, adapter_id: None };
            self.bound.insert((session, *id), bound);
        }
    }

    /// The debugger changed its mind, for example because a library was loaded.
    pub(crate) fn adapter_changed(&mut self, session: SessionId, reason: &str, answer: WireBreakpoint) {
        let Some(adapter_id) = answer.id else { return };
        let known = self.bound.iter_mut().find(|((owner, _), bound)| *owner == session && bound.adapter_id == Some(adapter_id));
        if let Some((_, bound)) = known {
            let line = bound.line;
            *bound = Bound::from(answer);
            bound.line = bound.line.or(line);
            bound.verified &= reason != "removed";
        }
    }

    /// The program stopped. Returns whether the debugger must hear of changes.
    pub(crate) fn stopped(&mut self, session: SessionId, hits: &[i64], at: Option<(&Path, usize)>) {
        let hit: Vec<_> = self
            .lines
            .iter()
            .filter(|point| match self.bound.get(&(session, point.id)) {
                Some(Bound { adapter_id: Some(id), .. }) if !hits.is_empty() => hits.contains(id),
                // Not every debugger says which one it was.
                Some(bound) => at.is_some_and(|(file, line)| {
                    same_file(&point.file, file) && bound.line.unwrap_or(point.line) == line
                }),
                None => false,
            })
            .map(|point| point.id)
            .collect();
        for id in hit {
            if self.hit.insert((session, id)) {
                let woken = self.lines.iter().filter(|point| point.rule.wait_for == Some(id));
                self.changes.files.extend(woken.map(|point| point.file.clone()));
            }
        }
        self.remove_once(session);
    }

    fn remove_once(&mut self, session: SessionId) {
        let once: Vec<_> = self.once.iter().filter(|(_, only)| **only == session).map(|(id, _)| *id).collect();
        once.into_iter().for_each(|id| self.remove(id));
    }

    pub(crate) fn session_ended(&mut self, session: SessionId) {
        self.remove_once(session);
        self.data.retain(|point| point.session != session);
        self.instructions.retain(|point| point.session != session);
        self.bound.retain(|(owner, _), _| *owner != session);
        self.hit.retain(|(owner, _)| *owner != session);
    }
}

impl From<WireBreakpoint> for Bound {
    fn from(answer: WireBreakpoint) -> Self {
        Self {
            verified: answer.verified,
            message: answer.message,
            line: answer.line.and_then(from_wire),
            adapter_id: answer.id,
        }
    }
}

fn refused_rule(rule: &Rule, can: &Capabilities) -> Option<&'static str> {
    if rule.condition.is_some() && !can.supports_conditional_breakpoints {
        return Some("this debugger has no conditions for breakpoints");
    }
    if rule.hit_count.is_some() && !can.supports_hit_conditional_breakpoints {
        return Some("this debugger does not count hits");
    }
    if rule.log_message.is_some() && !can.supports_log_points {
        return Some("this debugger has no log messages for breakpoints");
    }
    None
}

/// A line or column of the protocol as one of the editor.
pub(crate) fn from_wire(number: i64) -> Option<usize> {
    usize::try_from(number - 1).ok()
}

pub(crate) fn without_nulls(mut value: Value) -> Value {
    if let Some(fields) = value.as_object_mut() {
        fields.retain(|_, field| !field.is_null());
    }
    value
}

/// Debuggers write the same path in other ways: `c:\a`, `C:/a`.
pub fn same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if !cfg!(windows) {
        return false;
    }
    let plain = |path: &Path| path.to_string_lossy().trim_start_matches(r"\\?\").replace('/', "\\").to_lowercase();
    plain(a) == plain(b)
}
