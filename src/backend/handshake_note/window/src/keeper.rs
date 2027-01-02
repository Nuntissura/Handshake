//! The document of one window. What was typed here and what came from others moves each other in place, so that the
//! window does not wait for this thread and this thread does not wait for the window.

use std::collections::VecDeque;
use std::sync::mpsc;

use handshake_note_interface::{Actor, By};
use handshake_note_sync::place::{both, Piece};
use handshake_note_sync::wire::{Bytes, What};
use handshake_note_sync::{Document, SharedText};

use crate::{Said, ToWindow};

pub(crate) struct Local {
    pub number: u64,
    pub pieces: Vec<Piece>,
    /// The last change of others that was in the text when this was typed.
    pub seen: u64,
    pub by: By,
    pub what: String,
    pub continues: bool,
}

pub(crate) enum ToKeeper {
    Local(Local),
    Undo(u64, Actor),
    Redo(u64, Actor),
    /// Of others, or everything after the connection was broken.
    Remote {
        update: Vec<u8>,
        by: Option<By>,
    },
    Stop,
}

/// What goes to the backend, and the last action of the window that is in it.
pub(crate) struct Outgoing {
    pub what: What,
    pub made: u64,
}

/// What was typed and does not have an update yet.
struct Typed {
    pieces: Vec<Piece>,
    by: By,
    what: String,
    continues: bool,
    made: u64,
}

pub(crate) fn run(
    mut document: Document,
    messages: mpsc::Receiver<ToKeeper>,
    out: mpsc::Sender<Outgoing>,
    window: ToWindow,
) {
    // Changes of others that the window may not have had in its text when it typed.
    let mut others: VecDeque<(u64, Vec<Piece>)> = VecDeque::new();
    let (mut number, mut taken) = (0, 0);
    let mut typed: Option<Typed> = None;
    while let Ok(first) = messages.recv() {
        let mut next = Some(first);
        // What was typed in quick succession becomes one update.
        for _ in 0..512 {
            let Some(message) = next.take().or_else(|| messages.try_recv().ok()) else { break };
            match message {
                ToKeeper::Local(mut local) => {
                    while others.front().is_some_and(|other| other.0 <= local.seen) {
                        others.pop_front();
                    }
                    for (_, other) in &mut others {
                        (local.pieces, *other) = both(&local.pieces, other);
                    }
                    taken = local.number;
                    match &mut typed {
                        Some(typed) if local.continues && typed.by == local.by && typed.what == local.what => {
                            typed.pieces.extend(local.pieces);
                            typed.made = local.number;
                        }
                        _ => {
                            send_typed(&mut document, &mut typed, &out);
                            let Local { number, pieces, by, what, continues, .. } = local;
                            typed = Some(Typed { pieces, by, what, continues, made: number });
                        }
                    }
                }
                ToKeeper::Undo(made, who) => {
                    send_typed(&mut document, &mut typed, &out);
                    let _ = out.send(Outgoing { what: What::Undo { who }, made });
                }
                ToKeeper::Redo(made, who) => {
                    send_typed(&mut document, &mut typed, &out);
                    let _ = out.send(Outgoing { what: What::Redo { who }, made });
                }
                ToKeeper::Remote { update, by } => {
                    send_typed(&mut document, &mut typed, &out);
                    match document.take(&update) {
                        Ok(pieces) => {
                            number += 1;
                            others.push_back((number, pieces.clone()));
                            window.say(Said::Remote { number, pieces, taken, by });
                        }
                        Err(fault) => {
                            let why = format!("A change of someone else could not be read: {}.", fault.0);
                            window.say(Said::Trouble(Some(why)));
                            return;
                        }
                    }
                }
                ToKeeper::Stop => {
                    send_typed(&mut document, &mut typed, &out);
                    return;
                }
            }
        }
        send_typed(&mut document, &mut typed, &out);
    }
}

fn send_typed(document: &mut Document, typed: &mut Option<Typed>, out: &mpsc::Sender<Outgoing>) {
    if let Some(Typed { pieces, by, what, continues, made }) = typed.take() {
        let update = Bytes(document.change(&pieces));
        let _ = out.send(Outgoing { what: What::Change { update, by, what, continues }, made });
    }
}
