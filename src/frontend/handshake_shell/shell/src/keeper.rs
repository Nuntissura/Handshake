//! Between the window and the state behind it: the layout of the open workspace, and the setting "Reduce motion".

use std::rc::Rc;
use std::time::Duration;

use handshake_shell_app::{Act, App, Arrangement};
use handshake_shell_part::{Layout, MotionPreference, PartWaker, WindowKeeper};

/// The window may wait for about a second when it closes.
const ENDING: Duration = Duration::from_millis(900);

pub(crate) struct Keeper {
    app: Rc<App>,
    /// The number of the last stored layout that was put back.
    put_back: u64,
}

impl Keeper {
    pub(crate) fn new(app: Rc<App>) -> Self {
        Self { app, put_back: 0 }
    }
}

impl WindowKeeper for Keeper {
    fn started(&mut self, waker: PartWaker) {
        self.app.wake_with(move || waker.wake());
    }

    fn motion(&self) -> MotionPreference {
        self.app.seen().motion
    }

    fn restore(&mut self) -> Option<Layout> {
        let seen = self.app.seen();
        let (number, stored) = seen.arrange.as_ref().filter(|(number, _)| *number != self.put_back)?;
        self.put_back = *number;
        let Arrangement { left, right, share, right_in_front } = stored.clone();
        let focus = right.clone().filter(|_| right_in_front).unwrap_or_else(|| left.clone());
        Some(Layout { beside: std::iter::once(left).chain(right).collect(), share, focus })
    }

    fn changed(&mut self, layout: &Layout) {
        let Some(left) = layout.beside.first().cloned() else { return };
        let right = layout.beside.get(1).cloned();
        let right_in_front = right.as_ref() == Some(&layout.focus);
        self.app.act(Act::Arranged(Arrangement { left, right, share: layout.share, right_in_front }));
    }

    fn ending(&mut self) {
        let _ = self.app.store_now().recv_timeout(ENDING);
    }
}
