//! A permission that ends while the shell runs: the window that is open goes on, a new one gets no claim, and a lost
//! device is not replaced.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use handshake_shell_surface::{
    DeviceEvent, GaveUp, PresentConfig, PresentError, PresentHost, Shell, ShellApp, DEFAULT_RESERVE_PER_WINDOW,
};
use handshake_shell_window::{
    CommandSource, Event, LogicalSize, LoopConfig, PhysicalPosition, Placement, WindowClass, WindowCommand, WindowEvent,
    WindowKey, WindowSpec,
};
use handshake_vulkan_renderer::{ModuleId, NullDiagnostics, PolicyRevision, QuotaPolicy};

use crate::check;

const REASON: &str = "check.revoked";

#[derive(Default)]
struct Revoked {
    revoked: Cell<bool>,
    windows: RefCell<Vec<WindowKey>>,
    /// Frames presented when the second window was refused.
    frames: Cell<Option<u64>>,
    gave_up: Cell<bool>,
}

impl Revoked {
    fn open(&self, shell: &Shell<'_>) {
        let spec = WindowSpec {
            title: "hsk check revoked".to_owned(),
            inner: LogicalSize::new(220.0, 140.0),
            min_inner: None,
            placement: Placement::At(PhysicalPosition::new(40, 40)),
            class: WindowClass::Quiet,
        };
        self.windows.borrow_mut().push(shell.open_window(&CommandSource::host(1), spec).expect("a window"));
    }
}

impl ShellApp for Revoked {
    fn may_claim(&self) -> Result<(), &'static str> {
        if self.revoked.get() { Err(REASON) } else { Ok(()) }
    }

    fn on_event(&self, shell: &Shell<'_>, event: &Event) {
        let first = self.windows.borrow().first().copied();
        match event {
            Event::LoopStarted => self.open(shell),
            Event::Window { window, event: WindowEvent::Created { .. } } if Some(*window) == first => {
                check(shell.presentation(*window).is_some(), || "the first window has no surface".into());
                let show = WindowCommand::Show { activate: false };
                let shown = shell.control().command(&CommandSource::host(2), *window, show);
                check(shown.is_ok(), || format!("not shown: {shown:?}"));
                self.revoked.set(true);
                self.open(shell);
            }
            Event::Window { window, event: WindowEvent::Created { .. } } => {
                let (report, usage) = (shell.report(), shell.owner().usage());
                check(shell.presentation(*window).is_none() && usage.open_claims == 1, || format!("a new claim: {usage:?}"));
                check(report.last_error == Some(PresentError::Denied(REASON)), || format!("{report:?}"));
                self.frames.set(Some(report.frames_presented));
                let _ = shell.damage(first.expect("the first window"));
            }
            Event::Window { window, event: WindowEvent::FrameDue { .. } } if Some(*window) == first => {
                if self.frames.get().is_some_and(|before| shell.report().frames_presented >= before + 3) {
                    // The Vulkan layer reads these at each submission: the next one loses the device.
                    std::env::set_var("HSK_LOSSES", "1");
                    std::env::set_var("HSK_LOSE_AT", "1");
                }
                let _ = shell.damage(*window);
            }
            _ => {}
        }
    }

    fn on_device(&self, shell: &Shell<'_>, event: DeviceEvent) {
        match event {
            DeviceEvent::GaveUp(why) => {
                check(why == GaveUp::Rebind(REASON), || format!("gave up: {why:?}"));
                self.gave_up.set(true);
                let _ = shell.shutdown(0);
            }
            DeviceEvent::Rebound { .. } => check(false, || "a new device without permission".into()),
            _ => {}
        }
    }
}

pub fn run() -> i32 {
    let policy = QuotaPolicy::Configured {
        revision: PolicyRevision(1),
        limit_bytes: 4 * DEFAULT_RESERVE_PER_WINDOW,
        max_claims: 4,
        max_in_flight_per_claim: 16,
    };
    let app = Rc::new(Revoked::default());
    let host = PresentHost::open(PresentConfig::new(policy, ModuleId(214)), Arc::new(NullDiagnostics), app.clone());
    let host = host.unwrap_or_else(|reason| panic!("no device: {reason:?}"));
    let ended = handshake_shell_window::run(LoopConfig::default(), host.clone());
    let report = host.report();
    check(ended.is_ok() && app.gave_up.get(), || format!("ended early: {ended:?}"));
    check(report.device_losses == 1 && report.device_rebinds == 0, || format!("{report:?}"));
    // What was admitted before settles in the ledger.
    let settled = report.shutdown.is_some_and(|shutdown| shutdown.is_settled());
    check(settled && report.claims_settled == 1 && report.claims_abandoned == 0, || format!("not settled: {report:?}"));
    0
}
