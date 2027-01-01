//! Who may move focus, and where a window goes in the Z order. Decisions only; `platform::place` carries them out.

use std::time::Duration;

use crate::command::{Refusal, WindowClass};
use crate::origin::{Authority, EventTime};

/// How long after the handling of the Operator's close gesture posted its close command that command may come out of the
/// queue (MT-214 E3-F6, E4-F2). A posted command comes out of the queue ahead of input (PeekMessage, Remarks).
pub(crate) const CLOSE_GESTURE_LIFETIME: Duration = Duration::from_secs(1);

/// How a close command reached the window procedure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CommandFrom {
    /// Taken out of the thread's queue: posted, by anybody.
    Queue,
    /// Sent by this thread, or by the system on its behalf.
    ThisThread,
    /// Sent by another thread.
    OtherThread,
}

/// Whether a request to close a window is the Operator's (MT-214 E3-F6, E4-F2). Only the Operator's own close gesture on
/// the window makes one: Alt+F4, its close button or a double-click on its system menu, which the operating system
/// reported as hardware and the loop took out of its queue. The system turns the gesture into a close command
/// (`WM_SYSCOMMAND`, `SC_CLOSE`) while it handles the gesture's own message, and the command into the close message
/// (`WM_CLOSE`), sent from within it on the same thread (so Wine's default window procedure; should Windows' post it,
/// the Operator's close would count as anybody's, which only withholds the hand-on).
///
/// The command counts only when it is the one the system made of the gesture (E4-F2): sent by this thread while the
/// gesture's message is being handled, or the first one taken out of the queue after the handling of Alt+F4 posted one,
/// when none was queued before it (only Alt+F4's may be posted, E5-F4; `platform::closing`). A gesture whose handling
/// made no command, a press on the close button dragged off it or F4 without Alt, approves nothing, and a close command
/// another program posts after its handling, or during it for any gesture but Alt+F4, is nobody's (one posted within the
/// brief handling of an Alt+F4 that made none is the residual case). A close message
/// posted or sent by another program, or by this one, and a close command another thread sends, are nobody's approval;
/// such a request still lets a model remove the window once, and hands nothing on.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CloseWatch {
    /// The message of the Operator's close gesture is being handled.
    handling: bool,
    /// The handling of the Operator's close gesture posted a close command, then: the next one out of the queue is it.
    posted: Option<EventTime>,
    /// A close command that the Operator's gesture made is being carried out.
    closing: bool,
}

impl CloseWatch {
    /// The handling of the Operator's own press of a key or button, taken out of the queue, begins. Any press ends what
    /// an earlier gesture left. Returns what [`CloseWatch::press_ends`] puts back.
    pub(crate) fn press_begins(&mut self, close_gesture: bool) -> bool {
        self.posted = None;
        std::mem::replace(&mut self.handling, close_gesture)
    }

    /// The handling of the press ended.
    pub(crate) fn press_ends(&mut self, before: bool) {
        self.handling = before;
    }

    /// The handling of the Operator's close gesture just ended, and a close command for the window waits in the queue
    /// now that did not before it: the system posted it for the gesture.
    pub(crate) fn command_posted(&mut self, now: EventTime) {
        self.posted = Some(now);
    }

    /// A close command begins. Returns what [`CloseWatch::command_ends`] puts back.
    pub(crate) fn command_begins(&mut self, now: EventTime, from: CommandFrom) -> bool {
        let before = self.closing;
        self.closing = match from {
            CommandFrom::ThisThread => self.handling,
            CommandFrom::Queue => self
                .posted
                .take()
                .is_some_and(|at| now.since(at) <= CLOSE_GESTURE_LIFETIME),
            CommandFrom::OtherThread => false,
        };
        before
    }

    pub(crate) fn command_ends(&mut self, before: bool) {
        self.closing = before;
    }

    /// A close message: whether it is the Operator's. `sent_by_this_thread`: neither posted nor sent from another
    /// thread, as the system sends it from within a close command.
    pub(crate) fn message_is_operators(&self, sent_by_this_thread: bool) -> bool {
        self.closing && sent_by_this_thread
    }
}

/// Whether the Operator approved a removal (ACTIVATION_AFTER_REMOVAL): the Operator's own command, or an open request to
/// close the window that the Operator's own close gesture made (`close`: an open request, and whether it is one).
pub(crate) fn removal_approved(authority: Authority, close: Option<bool>) -> bool {
    authority == Authority::Operator || close == Some(true)
}

/// What is in the foreground, seen from one window of ours.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Foreground {
    /// Nothing.
    Nothing,
    /// This window, or a window it owns: the Operator works in it.
    This,
    /// Another window of this process.
    OurOther,
    /// Another program's window.
    Other {
        /// It is in the topmost band, where a window put behind it would become topmost itself.
        topmost: bool,
    },
}

/// Where a window goes in the Z order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ZPlace {
    /// Where it is.
    Keep,
    /// Below every other window.
    Bottom,
    /// Right behind the foreground window.
    BehindForeground,
}

/// How to show a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ShowPlan {
    pub(crate) activate: bool,
    pub(crate) place: ZPlace,
}

/// How to minimise a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MinimizePlan {
    /// The operating system activates the next window.
    ActivateNext,
    /// No window is activated.
    ActivateNothing,
}

/// `resizes`: the show ends a minimised or maximised state, so it changes the window's size and position. That needs
/// the authority a move or a resize needs (MT-214 R2-N1).
pub(crate) fn plan_show(
    class: WindowClass,
    activate: bool,
    authority: Authority,
    foreground: Foreground,
    resizes: bool,
) -> Result<ShowPlan, Refusal> {
    if resizes {
        may_change_geometry(authority, foreground)?;
    }
    if activate {
        if class == WindowClass::Quiet {
            return Err(Refusal::QuietWindow);
        }
        let ours = matches!(foreground, Foreground::This | Foreground::OurOther);
        return match authority {
            Authority::Operator | Authority::Launch => Ok(()),
            Authority::OwnForeground if ours => Ok(()),
            Authority::OwnForeground | Authority::Host | Authority::Model => {
                Err(Refusal::NeedsOperator)
            }
        }
        .map(|()| ShowPlan {
            activate: true,
            place: ZPlace::Keep,
        });
    }
    let place = match (class, foreground) {
        (WindowClass::Quiet, _) => ZPlace::Bottom,
        (WindowClass::Operator, Foreground::This) => ZPlace::Keep,
        (WindowClass::Operator, Foreground::OurOther | Foreground::Other { topmost: false }) => {
            ZPlace::BehindForeground
        }
        (WindowClass::Operator, Foreground::Nothing | Foreground::Other { topmost: true }) => {
            ZPlace::Bottom
        }
    };
    Ok(ShowPlan {
        activate: false,
        place,
    })
}

pub(crate) fn plan_minimize(
    class: WindowClass,
    authority: Authority,
    foreground: Foreground,
) -> Result<MinimizePlan, Refusal> {
    match (class, authority) {
        (WindowClass::Quiet, _) => Ok(MinimizePlan::ActivateNothing),
        (WindowClass::Operator, Authority::Operator) => Ok(MinimizePlan::ActivateNext),
        (WindowClass::Operator, Authority::Model) if foreground == Foreground::This => {
            Err(Refusal::WouldMoveFocus)
        }
        (WindowClass::Operator, _) => Ok(MinimizePlan::ActivateNothing),
    }
}

/// Whether a window may be hidden or destroyed. A model may not take away the window the Operator works in, unless
/// somebody asked to close it and that request is still open.
pub(crate) fn may_remove(
    authority: Authority,
    foreground: Foreground,
    close_requested: bool,
) -> Result<(), Refusal> {
    if authority == Authority::Model && foreground == Foreground::This && !close_requested {
        Err(Refusal::WouldMoveFocus)
    } else {
        Ok(())
    }
}

/// Whether a window may be moved or sized. A model may not do it to the window the Operator works in.
pub(crate) fn may_change_geometry(
    authority: Authority,
    foreground: Foreground,
) -> Result<(), Refusal> {
    if authority == Authority::Model && foreground == Foreground::This {
        Err(Refusal::OperatorsWindow)
    } else {
        Ok(())
    }
}

/// ACTIVATION_AFTER_REMOVAL (MT-214 R2-N5, confirmed by the Operator 2026-11-26: "a model cannot trigger it"): where
/// the keyboard goes when a window that held the activation is minimised, hidden or destroyed with the Operator's
/// approval ([`removal_approved`]) and the activation went nowhere. To the window's owner, else to the topmost other
/// window of this loop that the Operator may work in, else nowhere; and never while another program is in the
/// foreground, so a window the system gave the activation to keeps it. The caller passes only windows that may take
/// it: of the Operator's class, shown, not minimised, enabled. Without the approval nothing is handed on.
pub(crate) fn activation_after_removal<W>(
    approved: bool,
    activation_lost: bool,
    other_program_in_front: bool,
    owner: Option<W>,
    top_down: impl IntoIterator<Item = W>,
) -> Option<W> {
    if !approved || !activation_lost || other_program_in_front {
        return None;
    }
    owner.or_else(|| top_down.into_iter().next())
}

/// Whether the clipboard may be replaced. It belongs to the Operator; the launch of the process is no request to
/// replace it.
pub(crate) fn may_write_clipboard(
    authority: Authority,
    foreground: Foreground,
) -> Result<(), Refusal> {
    let ours = matches!(foreground, Foreground::This | Foreground::OurOther);
    match authority {
        Authority::Operator => Ok(()),
        Authority::OwnForeground if ours => Ok(()),
        Authority::Launch | Authority::OwnForeground | Authority::Host | Authority::Model => {
            Err(Refusal::NeedsOperator)
        }
    }
}
