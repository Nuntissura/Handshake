#![cfg(windows)]

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use handshake_shell_surface::{PresentConfig, PresentHost, Shell, ShellApp};
use handshake_shell_window::{
    CommandSource, DispatchedWake, Display, Event, FrameCause, FrameTicket, LogicalSize,
    LoopConfig, PhysicalPosition, Placement, WakeLane, WindowClass, WindowCommand, WindowEvent,
    WindowKey, WindowSpec,
};
use handshake_vulkan_renderer::{
    DeviceClass, DeviceFate, ModuleId, NullDiagnostics, PolicyRevision, QuotaPolicy,
};
use serde_json::{Value, json};

const TICK: Duration = Duration::from_millis(10);
const IDLE: Duration = Duration::from_millis(500);
const MINIMIZED_IDLE: Duration = Duration::from_millis(300);
const PHASE_LIMIT: Duration = Duration::from_secs(6);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Counts {
    submitted: u64,
    presented: u64,
    due: u64,
}

impl Counts {
    fn after_one_frame(self) -> Self {
        Self {
            submitted: self.submitted + 1,
            presented: self.presented + 1,
            due: self.due + 1,
        }
    }

    fn evidence(self) -> Value {
        json!({"submitted": self.submitted, "presented": self.presented, "due": self.due})
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Frame {
    counts: Counts,
    swapchain: u64,
    extent: [u32; 2],
}

impl Frame {
    fn evidence(self) -> Value {
        json!({
            "counts": self.counts.evidence(),
            "swapchain": self.swapchain,
            "extent": self.extent,
        })
    }
}

#[derive(Clone, Copy, Debug)]
enum Phase {
    Hidden,
    FirstFrame,
    Idle(Frame),
    Damage(Frame),
    Resize(Frame),
    Minimize(Frame),
    Minimized(Frame, Counts),
    Restore(Frame, Counts),
    Done,
}

struct Lifecycle {
    window: Option<WindowKey>,
    lane: Option<WakeLane>,
    phase: Phase,
    since: Instant,
    initial_damage_requested: bool,
    requested_ticket: Option<FrameTicket>,
    failure: Option<String>,
    evidence: serde_json::Map<String, Value>,
}

impl Lifecycle {
    fn new() -> Self {
        Self {
            window: None,
            lane: None,
            phase: Phase::Hidden,
            since: Instant::now(),
            initial_damage_requested: false,
            requested_ticket: None,
            failure: None,
            evidence: serde_json::Map::new(),
        }
    }

    fn enter(&mut self, phase: Phase) {
        self.phase = phase;
        self.since = Instant::now();
    }

    fn stop(&mut self, shell: &Shell<'_>, result: Result<(), String>) {
        self.failure = result.err();
        if let Some(lane) = self.lane.take() {
            lane.cancel();
        }
        self.enter(Phase::Done);
        shell
            .shutdown(i32::from(self.failure.is_some()))
            .expect("request presenter shutdown");
    }

    fn advance(&mut self, shell: &Shell<'_>) -> Result<bool, String> {
        let window = self.window.expect("a window was requested");
        let Some(state) = shell.control().window_state(window) else {
            return Ok(false);
        };
        let Some(presentation) = shell.presentation(window) else {
            return Ok(false);
        };
        let Some(progress) = presentation.progress else {
            return Ok(false);
        };
        let frames = shell
            .control()
            .frame_progress(window)
            .expect("window frame ledger");
        if state.class != WindowClass::Quiet || state.focused {
            return Err("the quiet window acquired focus or changed class".into());
        }
        let counts = Counts {
            submitted: shell.owner().counters().submitted,
            presented: progress.presented,
            due: frames.due,
        };
        let extent = [state.inner.width, state.inner.height];
        let frame = presentation.swapchain.and_then(|swapchain| {
            (state.display == Display::Normal
                && !presentation.suspended
                && frames.waiting.is_none()
                && !extent.contains(&0)
                && extent == [swapchain.extent.width, swapchain.extent.height])
            .then_some(Frame {
                counts,
                swapchain: swapchain.swapchain,
                extent,
            })
        });
        let suspended = state.display == Display::Minimized
            && presentation.suspended
            && presentation.swapchain.is_none();
        let command = |request| {
            shell
                .control()
                .command(&CommandSource::host(213), window, request)
                .map_err(|error| format!("window command refused: {error:?}"))
        };

        match self.phase {
            Phase::FirstFrame => {
                if let Some(frame) = frame.filter(|frame| frame.counts.presented > 0) {
                    self.evidence.insert("first".into(), frame.evidence());
                    self.evidence.insert(
                        "startup".into(),
                        json!({
                            "initial_damage_requested": self.initial_damage_requested,
                            "display": "Normal",
                            "matching_swapchain": true,
                            "pending": frames.waiting.is_some(),
                            "counts": counts.evidence(),
                        }),
                    );
                    self.enter(Phase::Idle(frame));
                } else if !self.initial_damage_requested
                    && frame.is_some()
                    && counts.due == 0
                    && presentation.last_error.is_none()
                {
                    shell
                        .damage(window)
                        .map_err(|error| format!("initial damage refused: {error:?}"))?;
                    self.initial_damage_requested = true;
                }
            }
            Phase::Idle(before) => {
                if frame != Some(before) {
                    return Err("the settled idle window changed or drew another frame".into());
                }
                if self.since.elapsed() >= IDLE {
                    self.evidence
                        .insert("idle_ms".into(), json!(self.since.elapsed().as_millis()));
                    self.evidence.insert("idle_end".into(), counts.evidence());
                    shell
                        .damage(window)
                        .map_err(|error| format!("damage refused: {error:?}"))?;
                    self.enter(Phase::Damage(before));
                }
            }
            Phase::Damage(before) => {
                let expected = before.counts.after_one_frame();
                if counts.due > expected.due
                    || counts.submitted > expected.submitted
                    || counts.presented > expected.presented
                {
                    return Err(format!(
                        "one damage exceeded the expected counters: {counts:?}"
                    ));
                }
                if let Some(after) = frame.filter(|frame| frame.counts == expected) {
                    let ticket = self
                        .requested_ticket
                        .ok_or("damage produced no requested ticket")?;
                    if after.swapchain != before.swapchain || after.extent != before.extent {
                        return Err("the isolated damage changed the swapchain".into());
                    }
                    self.evidence.insert(
                        "damage".into(),
                        json!({
                            "before": before.counts.evidence(),
                            "after": counts.evidence(),
                            "cause": "Requested",
                            "ticket": format!("{ticket:?}"),
                        }),
                    );
                    command(WindowCommand::SetInnerSize(LogicalSize::new(200.0, 120.0)))?;
                    self.enter(Phase::Resize(after));
                }
            }
            Phase::Resize(before) => {
                if let Some(after) = frame.filter(|frame| {
                    frame.swapchain > before.swapchain
                        && frame.extent != before.extent
                        && frame.counts.presented > before.counts.presented
                }) {
                    let memory = shell
                        .owner()
                        .memory_use()
                        .map_err(|error| format!("{error:?}"))?;
                    if memory.swapchains == 1 {
                        self.evidence.insert("resized".into(), after.evidence());
                        self.evidence
                            .insert("resized_live_swapchains".into(), json!(memory.swapchains));
                        command(WindowCommand::Minimize)?;
                        self.enter(Phase::Minimize(after));
                    }
                }
            }
            Phase::Minimize(resized) if suspended => {
                self.enter(Phase::Minimized(resized, counts));
            }
            Phase::Minimized(resized, before) => {
                if !suspended || counts != before {
                    return Err("the minimized window resumed or drew a frame".into());
                }
                if self.since.elapsed() >= MINIMIZED_IDLE {
                    self.evidence.insert(
                        "minimized".into(),
                        json!({
                            "display": "Minimized", "suspended": true, "active_swapchain": null,
                            "elapsed_ms": self.since.elapsed().as_millis(),
                            "before": before.evidence(), "after": counts.evidence(),
                        }),
                    );
                    command(WindowCommand::Restore { activate: false })?;
                    self.enter(Phase::Restore(resized, counts));
                }
            }
            Phase::Restore(resized, before) => {
                if let Some(restored) = frame.filter(|frame| {
                    frame.swapchain > resized.swapchain && frame.counts.presented > before.presented
                }) {
                    self.evidence.insert("restored".into(), restored.evidence());
                    return Ok(true);
                }
            }
            Phase::Hidden | Phase::Minimize(_) | Phase::Done => {}
        }
        Ok(false)
    }
}

struct QuietWindow(RefCell<Lifecycle>);

impl ShellApp for QuietWindow {
    fn on_event(&self, shell: &Shell<'_>, event: &Event) {
        let mut lifecycle = self.0.borrow_mut();
        match event {
            Event::LoopStarted => {
                let lane = shell
                    .control()
                    .open_wake_lane()
                    .expect("open the test wake lane");
                lane.request(0, TICK).expect("arm the test wake lane");
                lifecycle.lane = Some(lane);
                lifecycle.window = Some(
                    shell
                        .open_window(
                            &CommandSource::host(213),
                            WindowSpec {
                                title: "Quiet swapchain".into(),
                                inner: LogicalSize::new(240.0, 160.0),
                                min_inner: None,
                                placement: Placement::At(PhysicalPosition::new(40, 40)),
                                class: WindowClass::Quiet,
                            },
                        )
                        .expect("request one quiet window"),
                );
            }
            Event::Window { window, event } if Some(*window) == lifecycle.window => match event {
                WindowEvent::Created { .. } => {
                    let state = shell
                        .control()
                        .window_state(*window)
                        .expect("created window");
                    let presentation = shell.presentation(*window).expect("created presentation");
                    if state.display != Display::Hidden
                        || state.focused
                        || presentation.swapchain.is_none()
                    {
                        lifecycle.stop(
                            shell,
                            Err("the window did not start hidden with a swapchain".into()),
                        );
                    } else {
                        lifecycle
                            .evidence
                            .insert("created_hidden".into(), json!(true));
                        shell
                            .control()
                            .command(
                                &CommandSource::host(213),
                                *window,
                                WindowCommand::Show { activate: false },
                            )
                            .expect("show the quiet window");
                        lifecycle.enter(Phase::FirstFrame);
                    }
                }
                WindowEvent::FrameDue {
                    ticket,
                    cause: FrameCause::Requested,
                } if matches!(lifecycle.phase, Phase::Damage(_)) => {
                    if lifecycle.requested_ticket.replace(*ticket).is_some() {
                        lifecycle.stop(shell, Err("more than one requested damage ticket".into()));
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn on_wake(&self, shell: &Shell<'_>, wake: &DispatchedWake<'_>) {
        let mut lifecycle = self.0.borrow_mut();
        if !lifecycle
            .lane
            .as_ref()
            .is_some_and(|lane| lane.id() == wake.lane())
        {
            return;
        }
        if lifecycle.since.elapsed() >= PHASE_LIMIT {
            let reason = if matches!(lifecycle.phase, Phase::FirstFrame) {
                let window = lifecycle.window.expect("a window was requested");
                let state = shell
                    .control()
                    .window_state(window)
                    .map(|state| (state.display, state.inner));
                let swapchain = shell.presentation(window).map(|presentation| {
                    (
                        presentation.suspended,
                        presentation.swapchain.map(|swapchain| swapchain.extent),
                        presentation.last_error,
                    )
                });
                let frames = shell.control().frame_progress(window);
                let submitted = shell.owner().counters().submitted;
                format!(
                    "timed out in FirstFrame: initial_damage_requested={}, window={state:?}, \
                     swapchain={swapchain:?}, frames={frames:?}, submitted={submitted}, {:?}",
                    lifecycle.initial_damage_requested,
                    shell.report(),
                )
            } else {
                format!("timed out in {:?}: {:?}", lifecycle.phase, shell.report())
            };
            lifecycle.stop(shell, Err(reason));
            return;
        }
        match lifecycle.advance(shell) {
            Ok(true) => lifecycle.stop(shell, Ok(())),
            Err(error) => lifecycle.stop(shell, Err(error)),
            Ok(false) => lifecycle
                .lane
                .as_ref()
                .expect("own lane")
                .request(0, TICK)
                .expect("schedule next observation"),
        }
    }
}

#[test]
#[ignore = "requires an attested private desktop and Vulkan hardware preflight"]
fn quiet_window_presents_resizes_minimizes_and_restores() {
    let policy = QuotaPolicy::Configured {
        revision: PolicyRevision(214),
        limit_bytes: 4 << 30,
        max_claims: 1,
        max_in_flight_per_claim: 64,
    };
    let app = Rc::new(QuietWindow(RefCell::new(Lifecycle::new())));
    let host = PresentHost::open(
        PresentConfig::new(policy, ModuleId(214)),
        Arc::new(NullDiagnostics),
        app.clone(),
    )
    .expect("open a real Vulkan presenter");
    let device = host.owner().identity();
    assert!(!matches!(
        device.class,
        DeviceClass::Cpu | DeviceClass::Other
    ));
    let binding = host.owner().device().expect("live presentation device");
    assert_eq!(binding.key, device.key);
    assert!(!binding.lost);

    let run = handshake_shell_window::run(LoopConfig::default(), host.clone())
        .expect("run the quiet window loop");
    let lifecycle = app.0.borrow();
    assert!(lifecycle.failure.is_none(), "{:?}", lifecycle.failure);
    assert!(matches!(lifecycle.phase, Phase::Done));
    assert!(
        lifecycle.evidence.contains_key("restored"),
        "every phase ran"
    );
    assert_eq!(run.exit_code, 0);
    assert_eq!(
        (
            run.windows_created,
            run.windows_destroyed,
            run.windows_left,
            run.quiet_broken
        ),
        (1, 1, 0, 0)
    );

    let report = host.report();
    assert_eq!(
        (
            report.surfaces_made,
            report.surfaces_released,
            report.targets_released
        ),
        (1, 1, 1)
    );
    assert_eq!((report.claims_settled, report.claims_abandoned), (1, 0));
    assert_eq!(report.device_losses, 0);
    let shutdown = report.shutdown.expect("presenter closed the GPU owner");
    assert!(
        shutdown.is_settled(),
        "owner resources remained: {shutdown:?}"
    );
    assert_eq!(shutdown.device, DeviceFate::Destroyed);
    let proof = json!({
        "device": {
            "vendor_id": device.key.vendor_id, "device_id": device.key.device_id,
            "class": device.class.key(), "api_version": device.api_version,
            "driver_id": device.driver_id, "driver_version": device.driver_version,
            "queue_family": device.queue_family, "generation": binding.generation,
        },
        "lifecycle": lifecycle.evidence,
        "windows": {
            "created": run.windows_created, "destroyed": run.windows_destroyed,
            "left": run.windows_left, "quiet_broken": run.quiet_broken,
        },
        "release": {
            "surfaces": report.surfaces_released, "targets": report.targets_released,
            "claims": report.claims_settled, "abandoned": report.claims_abandoned,
            "open_claims": shutdown.open_claims, "in_flight": shutdown.in_flight,
            "shutdown": format!("{:?}", shutdown.device),
        },
    });
    println!("S3_QUIET_SWAPCHAIN {proof}");
}
