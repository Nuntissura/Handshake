//! Going back to the layout that a new workspace has: a question first, then the windows of popped-out panes close.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Asks,
    ClosesWindows,
}

/// `A` is the account that asked. The question holds for that account and workspace only.
#[derive(Debug)]
pub struct Reset<A> {
    pub workspace: String,
    pub account: Option<A>,
    phase: Phase,
    focus_cancel: bool,
    error: Option<String>,
}

impl<A> Reset<A> {
    pub fn ask(workspace: &str, account: Option<A>) -> Self {
        Self { workspace: workspace.to_owned(), account, phase: Phase::Asks, focus_cancel: true, error: None }
    }

    /// The person said yes. The layout is replaced when the last window of a popped-out pane is closed.
    pub fn wait_for_windows(&mut self) {
        self.phase = Phase::ClosesWindows;
    }

    pub fn closes_windows(&self) -> bool {
        self.phase == Phase::ClosesWindows
    }

    /// It did not work, and the question comes back with the reason.
    pub fn failed(&mut self, reason: impl std::fmt::Display) {
        self.phase = Phase::Asks;
        self.focus_cancel = true;
        self.error = Some(format!("Layout reset failed: {reason}"));
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Once for each time the question is asked: Cancel gets the keyboard.
    pub fn take_focus(&mut self) -> bool {
        std::mem::take(&mut self.focus_cancel)
    }
}
