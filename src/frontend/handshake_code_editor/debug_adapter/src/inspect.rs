//! Looking closer at a program that stands still, and moving it: another line, one call, memory and machine code.

use std::path::Path;
use std::sync::Arc;

use base64::prelude::{Engine, BASE64_STANDARD};
use serde_json::{json, Value};

use crate::breakpoints::from_wire;
use crate::connection::Connection;
use crate::protocol::{address, Module, Source, Target, WireInstructions, WireMemory, WireModules};
use crate::session::{file_source, typed, Session, Step};
use crate::state::SessionState;

const MODULES: usize = 1000;
/// How many instructions are fetched at a time.
const INSTRUCTIONS: i64 = 64;

/// A piece of the memory of the program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Memory {
    /// Where the first byte is.
    pub address: u64,
    pub bytes: Vec<u8>,
    /// So many bytes after these cannot be read.
    pub unreadable: usize,
}

/// The machine code around the place where the program stands.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Disassembly {
    /// In the order of their addresses, without gaps.
    pub instructions: Vec<Instruction>,
    /// The instruction that runs next in the shown frame.
    pub current: Option<u64>,
    /// Why there is no machine code.
    pub failure: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instruction {
    /// Also its id on the screen, and where an instruction breakpoint goes.
    pub address: u64,
    /// As the debugger writes them, such as `48 89 e5`.
    pub bytes: Option<String>,
    pub text: String,
    /// The name of the function that starts here or that it belongs to.
    pub symbol: Option<String>,
    /// The line of the source it was made from; lines start at 0.
    pub source: Option<(Source, usize)>,
}

impl SessionState {
    pub(crate) fn add_module(&mut self, module: Module) {
        match self.modules.iter_mut().find(|known| known.id == module.id) {
            Some(known) => *known = module,
            None => self.modules.push(module),
        }
    }
}

impl Session {
    /// The places on this line where the program can go on, for [`Self::jump`].
    pub async fn jump_targets(&self, file: &Path, line: usize) -> Result<Vec<Target>, String> {
        let connection = self.that_can(|state| state.can.supports_goto_targets_request, "cannot jump to a line")?;
        let arguments = json!({ "source": file_source(file), "line": line + 1 });
        targets(connection.request("gotoTargets", arguments).await)
    }

    /// Lets the shown thread go on from there, without running what lies between. It stays stopped.
    pub fn jump(self: &Arc<Self>, target: &Target) {
        let (Some(connection), Some(thread)) = (self.connection(), self.read(SessionState::stopped_thread)) else { return };
        let (session, arguments) = (Arc::clone(self), json!({ "threadId": thread, "targetId": target.id }));
        self.report(async move {
            let stops = session.read(|state| state.stops);
            let answer = connection.request("goto", arguments).await?;
            // Most debuggers report a new stop. For one that does not, look where it is now.
            if session.read(|state| state.stops == stops) {
                session.invalidated(connection, &[]);
            }
            Ok(answer)
        });
    }

    /// The calls on the current line of the shown frame, for [`Self::step_into`].
    pub async fn step_targets(&self) -> Result<Vec<Target>, String> {
        let can = |state: &SessionState| state.can.supports_step_in_targets_request;
        let connection = self.that_can(can, "cannot tell which calls are on a line")?;
        let frame = self.read(|state| state.focused_frame().map(|frame| frame.id)).ok_or("the program does not stand still")?;
        targets(connection.request("stepInTargets", json!({ "frameId": frame })).await)
    }

    /// Steps into this call and over the others on the line.
    pub fn step_into(self: &Arc<Self>, target: &Target) {
        self.control("stepIn", |thread| json!({ "threadId": thread, "targetId": target.id }));
    }

    /// The same as [`Self::step`], for one machine instruction instead of a line.
    pub fn step_instruction(self: &Arc<Self>, step: Step) {
        self.control(step.command(), |thread| json!({ "threadId": thread, "granularity": "instruction" }));
    }

    /// Fetches the list of loaded modules. After that the debugger keeps it up to date.
    pub async fn load_modules(&self) -> Result<(), String> {
        let connection = self.that_can(|state| state.can.supports_modules_request, "has no list of modules")?;
        let mut start = 0;
        loop {
            let arguments = json!({ "startModule": start, "moduleCount": MODULES });
            let part: WireModules = typed(connection.request("modules", arguments).await)?;
            let count = part.modules.len();
            start += count;
            self.update(|state| part.modules.into_iter().for_each(|module| state.add_module(module)));
            let total = part.total_modules.and_then(|total| usize::try_from(total).ok());
            // Some give all modules whatever was asked for, and do not say how many there are.
            if count == 0 || total.map_or(count != MODULES, |total| start >= total) {
                return Ok(());
            }
        }
    }

    /// Reads memory. `reference` is [`Node::memory`](crate::Node::memory) or an address such as `0x7ff6a0001000`;
    /// `offset` counts bytes from there.
    pub async fn read_memory(&self, reference: &str, offset: i64, count: usize) -> Result<Memory, String> {
        let connection = self.that_can(|state| state.can.supports_read_memory_request, "cannot read memory")?;
        let arguments = json!({ "memoryReference": reference, "offset": offset, "count": count });
        let answer = connection.request("readMemory", arguments).await?;
        let memory: WireMemory = if answer.is_null() { WireMemory::default() } else { typed(Ok(answer))? };
        let bytes = BASE64_STANDARD.decode(&memory.data).map_err(|error| format!("the debugger gave unreadable memory: {error}"))?;
        if bytes.is_empty() && count > 0 {
            return Err("there is no memory that can be read here".to_owned());
        }
        let address = address(&memory.address).ok_or("the debugger gave no address")?;
        Ok(Memory { address, bytes, unreadable: memory.unreadable_bytes })
    }

    /// Changes memory of the stopped program. Returns how many bytes were written.
    pub async fn write_memory(self: &Arc<Self>, reference: &str, offset: i64, bytes: &[u8]) -> Result<usize, String> {
        let connection = self.that_can(|state| state.can.supports_write_memory_request, "cannot change memory")?;
        let arguments = json!({ "memoryReference": reference, "offset": offset, "data": BASE64_STANDARD.encode(bytes) });
        let answer = connection.request("writeMemory", arguments).await?;
        self.show_again().await;
        // The count is only given when a part was written.
        Ok(answer["bytesWritten"].as_u64().and_then(|count| usize::try_from(count).ok()).unwrap_or(bytes.len()))
    }

    /// Opens the machine code of the shown frame. From then on it goes along with every stop, until it is hidden.
    pub async fn show_disassembly(&self) -> Result<(), String> {
        self.that_can(|state| state.can.supports_disassemble_request, "cannot show machine code")?;
        self.update(|state| state.disassembly = Some(Disassembly::default()));
        self.follow_disassembly().await;
        Ok(())
    }

    pub fn hide_disassembly(&self) {
        self.update(|state| state.disassembly = None);
    }

    /// Adds instructions before the first one, or after the last one.
    pub async fn more_instructions(&self, before: bool) -> Result<(), String> {
        let connection = self.that_can(|state| state.can.supports_disassemble_request, "cannot show machine code")?;
        let edge = self.read(|state| {
            let instructions = &state.disassembly.as_ref()?.instructions;
            if before { instructions.first() } else { instructions.last() }.map(|instruction| instruction.address)
        });
        let Some(edge) = edge else { return Ok(()) };
        // With the one at the edge, because CodeLLDB refuses a range that does not hold the address it is told.
        let from = if before { -INSTRUCTIONS } else { 0 };
        let mut more = disassemble(&connection, &format!("{edge:#x}"), from, INSTRUCTIONS + 1).await?;
        self.update(|state| {
            let Some(shown) = &mut state.disassembly else { return };
            if before && shown.instructions.first().is_some_and(|first| first.address == edge) {
                more.retain(|instruction| instruction.address < edge);
                shown.instructions.splice(0..0, more);
            } else if !before && shown.instructions.last().is_some_and(|last| last.address == edge) {
                more.retain(|instruction| instruction.address > edge);
                shown.instructions.append(&mut more);
            }
        });
        Ok(())
    }

    /// Goes to the instruction of the shown frame, and fetches what is around it when that is not there yet.
    pub(crate) async fn follow_disassembly(&self) {
        let Some(connection) = self.connection() else { return };
        let (view, reference) = self.update(|state| {
            let reference = state.focused_frame().and_then(|frame| frame.instruction.clone());
            let current = reference.as_deref().and_then(address);
            let Some(shown) = &mut state.disassembly else { return (state.view, None) };
            shown.current = current;
            let known = shown.instructions.iter().any(|instruction| Some(instruction.address) == current);
            if reference.is_none() {
                *shown = Disassembly { failure: Some("the debugger does not say where this is".to_owned()), ..Disassembly::default() };
            }
            (state.view, reference.filter(|_| !known))
        });
        let Some(reference) = reference else { return };
        let fetched = disassemble(&connection, &reference, -INSTRUCTIONS / 2, INSTRUCTIONS).await;
        self.update(|state| {
            if let (Some(shown), true) = (&mut state.disassembly, state.view == view) {
                (shown.instructions, shown.failure) = match fetched {
                    Ok(instructions) => (instructions, None),
                    Err(error) => (Vec::new(), Some(error)),
                };
            }
        });
    }

    fn that_can(&self, can: impl FnOnce(&SessionState) -> bool, cannot: &str) -> Result<Arc<Connection>, String> {
        let connection = self.connection().ok_or("nothing is being debugged")?;
        if self.read(can) { Ok(connection) } else { Err(format!("this debugger {cannot}")) }
    }
}

fn targets(answer: Result<Value, String>) -> Result<Vec<Target>, String> {
    typed(Ok(answer?["targets"].take()))
}

async fn disassemble(connection: &Connection, reference: &str, from: i64, count: i64) -> Result<Vec<Instruction>, String> {
    let arguments = json!({
        "memoryReference": reference,
        "instructionOffset": from,
        "instructionCount": count,
        "resolveSymbols": true,
    });
    let answer = typed::<WireInstructions>(connection.request("disassemble", arguments).await)?;
    let mut source = None;
    let mut instructions = Vec::new();
    for wire in answer.instructions {
        // A source that is not repeated still holds.
        source = wire.location.or(source);
        // Filler, where there are no instructions.
        if wire.presentation_hint.as_deref() == Some("invalid") {
            continue;
        }
        let Some(address) = address(&wire.address) else { continue };
        instructions.push(Instruction {
            address,
            bytes: wire.instruction_bytes.map(|bytes| bytes.trim_end().to_owned()),
            text: wire.instruction,
            symbol: wire.symbol,
            source: source.clone().zip(wire.line.and_then(from_wire)),
        });
    }
    Ok(instructions)
}
