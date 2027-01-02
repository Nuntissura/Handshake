//! The shell program: the five crates composed into one process (MT-214 S5, AC214-10, AC214-11, AC214-12).
//!
//! Composition only. The window crate's loop, the surface crate's presenter on the central GPU owner, the input crate's
//! tracker, the accessibility crate's hub and this crate's heartbeat are wired to one another here; the program draws
//! nothing of its own beyond the presenter's cleared frame, holds no widget, pane, layout or domain state, and opens no
//! pane. What it shows is the shell frame: one quiet window and, in its accessibility tree, one named group.
//!
//! # Startup (AC214-10)
//!
//! [`run_program`] is the one place the device is opened, from an [`IssuedAuthority`]. The product gets one only
//! through [`crate::run_product`], which refuses without `device.gpu.shell` under the kernel issuer, so a refused start
//! has opened no device, window or ring. A device that is missing or rejected ends the program with
//! [`ExitKind::DeviceUnavailable`] and the owner's typed reason.
//!
//! The issuer is asked again before the device opens, before each new window claim and before a lost device is replaced.
//! The authority is dropped when the shutdown begins, which revokes it. Work already admitted is the graphics ledger's
//! until it settles.
//!
//! # What the loop does
//!
//! - `LoopStarted`: the heartbeat opens on the ring (if the caller gave one) and starts, a wake lane takes the
//!   accessibility notices, and the root window is asked for, hidden.
//! - `Created`: the window's accessibility tree and content are attached while it is hidden. It is shown when the
//!   presenter says that it can draw ([`ShellApp::on_ready`]). A refused root ends the run. A refused detached window
//!   closes alone. A window with a slot can retry configuration on its first frame.
//! - Every event: the input tracker and the accessibility hub follow it, the heartbeat takes a turn. The parts of the
//!   root window take the typed input; the tracker's requests to the window (input method on or off, candidate area) are
//!   carried out.
//! - A tool's request through the accessibility tree wakes the loop; the part that the node is of carries it out.
//! - Close of the root window, or the end the caller asked for: [`Shell::shutdown`].
//!
//! # Shutdown (AC214-11)
//!
//! `ShutdownBegan`: the accessibility adapters let go of their windows (the window crate refuses to destroy them
//! before), then the presenter releases surfaces, settles claims and closes the owner. The heartbeat keeps beating
//! through that drain. At `LoopEnding`, with the loop still running, the heartbeat has stopped and the program checks
//! what the owner reported: every claim settled, nothing retained or in flight, the device destroyed, every window
//! destroyed. Only then, and only when no typed failure ended the run, does it write the ring's `Shutdown` marker and ask
//! the [`ShutdownWatcher`] to acknowledge (MT-215 HB-3). A shutdown that is not settled, or a run that ended in a typed
//! failure, is never acknowledged; an unsettled one ends with [`ExitKind::ShutdownUnsettled`].
//! A crash leaves the operating system's exception handler and the panic hook as they are: this crate installs neither.
//!
//! # Several windows (AC214-8)
//!
//! The root window and the detached windows ([`WindowKind`]: detached panes and the detached Settings window) share the
//! one presenter, and so one device and one owner ledger: each has its own claim, surface and accessibility tree.
//! [`ProgramConfig::plan`] opens and closes detached windows in order ([`Action`]); the UI layer's requests to detach or
//! close take the same road when it exists. Closing a detached window releases only its surface and claim: the others
//! keep presenting, and the program records that they did ([`ProgramReport::survivors_presented`]). Closing the root
//! window ends the program, with every other window closed in the drain. A window key is never used again in a run, and
//! the program checks it ([`ProgramReport::key_reuse`]).
//!
//! # Device loss and the unavailable state (AC214-9)
//!
//! The presenter recovers a lost device (the surface crate's module documentation): every window's surface is released,
//! the owner replaces the device, each claim moves onto it and each window draws again. Meanwhile this program keeps what
//! the person types and, when it lasts, says so in the title and to assistive tools (`restarting.rs`). When no device
//! comes back it ends with [`ExitKind::DeviceUnavailable`] and an [`UnavailableState`], as it does when no device
//! opened at the start. The state is typed and readable; the drawn
//! presentation waits for the UI layer, and no other renderer is tried.
//!
//! # Window content
//!
//! The program draws only the presenter's cleared frame. A caller that draws gives [`ProgramConfig::content`]: for each
//! window that has a presenter slot the program calls it once, before the window is first shown, and the caller installs
//! its drawing provider there with [`Shell::set_content`], on that window's own Display claim. A refused installation
//! ends the program with [`ExitKind::NoWindow`] and shows nothing. Without one every window stays the cleared frame.
//! The product gives [`ProgramConfig::parts`] instead: they share the root window (crate `handshake_shell_parts`).
//!
//! # Not here yet
//!
//! The windows run on the start allowance (GPU-QUOTA-017): four windows over all processes of the installation. The limit
//! of the installation replaces it after sign-in, once the backend serves it. The UI layer's requests to detach and close are not published; [`ProgramConfig::plan`] stands in.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use handshake_diag_ring::ring::DiagRingWriterV2;
use handshake_diag_ring::schema::DiagEventV2;
use handshake_diag_ring::{DiagEvent, DiagEventCode, DiagPhase, DiagSeverity};
use handshake_internal_diagnostics::TypedRecorder;
use handshake_kernel_authority::Denial;
use handshake_shell_accessibility::{AccessReport, Accessibility, SemanticFrame};
use handshake_shell_input::{InputEvent, InputReport, InputTracker};
use handshake_shell_part::{NoKeeper, Part, WindowKeeper};
use handshake_shell_backend::Backend;
use handshake_shell_parts::{MenuSource, PartHost};
use handshake_shell_surface::{
    ContentRefusal, DeviceEvent, PresentConfig, PresentError, PresentHost, PresentReport, Shell, ShellApp,
};
use handshake_shell_window::{
    CommandSource, Control, DispatchedWake, Event, LogicalSize, LoopConfig, LoopError, Placement,
    Refusal, RunReport, WakeLane, WakeRefused, WindowClass, WindowCommand, WindowEvent, WindowKey, WindowSpec,
};
use handshake_shortcuts::Shortcuts;
use handshake_vulkan_renderer::{LedgerCounters, ModuleId, QuotaPolicy};

use crate::argus::Argus;
use crate::authority::IssuedAuthority;
use crate::gpu_diagnostics::{GpuDiagnostics, Observation};
use crate::heartbeat::{DeviceLossRing, RingHeartbeat, ShellHeartbeat};
use crate::outcome::{conclude, may_acknowledge, shutdown_settled, ExitKind};
use crate::quota::WindowQuota;
use crate::shutdown::{ShutdownWatcher, WatcherAck};
use crate::unavailable::{unavailable_after, UnavailableState};
use crate::windows::{survivors_presented, Action, DetachedSpec, KindCounts, WindowBook, WindowKind};

#[path = "restarting.rs"]
mod restarting;
use restarting::Restarting;

/// The module number the shell's claims carry. Attribution only; no canonical number is verified here.
const MODULE: ModuleId = ModuleId(214);
/// The name of the one group of the shell frame, in the window's accessibility tree.
const SHELL_FRAME_NAME: &str = "Handshake shell";
/// Accessibility requests and queued GPU observations share this wake.
const NOTICE: u64 = 1;
/// A wake of the tick lane: look at the end the caller asked for.
const TICK: u64 = 2;
/// How often the end the caller asked for is looked at. Armed only when one was asked for.
const TICK_EVERY: Duration = Duration::from_millis(100);

/// When the program ends by itself. Neither is set for a run that lasts until the window is closed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EndAfter {
    /// This long after the loop started.
    pub time: Option<Duration>,
    /// Once this many frames were presented.
    pub frames_presented: Option<u64>,
}

/// Installs the drawing provider of one window with [`Shell::set_content`]. Called on the loop's thread, once for each
/// window that has a presenter slot, before that window is first shown.
pub type ContentInstaller = Box<dyn FnMut(&Shell<'_>, WindowKey, WindowKind) -> Result<(), ContentRefusal>>;

/// How to run the program.
pub struct ProgramConfig {
    /// The window's title and its accessibility name.
    pub title: String,
    /// The window's size.
    pub size: LogicalSize,
    /// The root window's class. Quiet never takes the foreground, the keyboard or a place above other windows; the
    /// product's root is [`WindowClass::Operator`] ([`ProgramConfig::operator_root`], WP012-SHELL-ROOT-WINDOW-20261127).
    /// Detached panes and detached Settings stay quiet windows whatever this is.
    pub class: WindowClass,
    /// The Operator started this process to work in it: the root is activated once, with the launch authority, when it
    /// is first shown. Only for an Operator root.
    pub launched_by_operator: bool,
    /// Where the window goes; the primary monitor's centre when `None`.
    pub placement: Option<Placement>,
    /// The diagnostics ring the heartbeat writes, made by the caller: the launcher's version 2 ring, the one a watcher
    /// started with its nonce reads. The heartbeat is silent without one.
    pub ring: Option<DiagRingWriterV2>,
    /// When the program ends by itself.
    pub end_after: EndAfter,
    /// What the program does by itself after it starts: detached windows opened and closed, in order (AC214-8).
    pub plan: Vec<Action>,
    /// Optional adapter of this program's windows to the caller's authorized Argus session.
    pub argus: Option<Argus>,
    /// What draws in the program's windows; every window stays the presenter's cleared frame when `None`.
    pub content: Option<ContentInstaller>,
    /// The parts of the root window: they draw in it instead of `content`, and take its input.
    pub parts: Vec<Box<dyn Part>>,
    /// Keeps the layout of the parts and the motion setting.
    pub keeper: Box<dyn WindowKeeper>,
    /// Every key of the root window goes through them; the parts that show or change them have the same.
    pub shortcuts: Rc<RefCell<Shortcuts>>,
    /// How the menu bar is, and where the person works, for the list of commands.
    pub menus: MenuSource,
    /// The person's backend. The parts need one, also when it does not answer.
    pub backend: Option<Rc<Backend>>,
}

impl ProgramConfig {
    /// A quiet 960 by 600 window, centred on the primary monitor, until it is closed.
    pub fn new(ring: Option<DiagRingWriterV2>) -> Self {
        Self {
            title: "Handshake shell".to_owned(),
            size: LogicalSize::new(960.0, 600.0),
            class: WindowClass::Quiet,
            launched_by_operator: false,
            placement: None,
            ring,
            end_after: EndAfter::default(),
            plan: Vec::new(),
            argus: None,
            content: None,
            parts: Vec::new(),
            keeper: Box::new(NoKeeper),
            shortcuts: Rc::new(RefCell::new(Shortcuts::new([]))),
            menus: MenuSource::default(),
            backend: None,
        }
    }
}

impl ProgramConfig {
    /// The product's root: an Operator window that takes the focus once, at the Operator's launch (the launch
    /// authority, used once), and whose close ends the process. WP012-SHELL-ROOT-WINDOW-20261127: "Operator window,
    /// closes app". Only the product binary calls this.
    pub fn operator_root(ring: Option<DiagRingWriterV2>) -> Self {
        Self {
            class: WindowClass::Operator,
            launched_by_operator: true,
            ..Self::new(ring)
        }
    }
}

/// Mechanical counters and the locally recorded typed shutdown event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProgramReport {
    /// The window crate's run.
    pub run: RunReport,
    /// The presenter's counters.
    pub present: PresentReport,
    /// The input tracker's counters.
    pub input: InputReport,
    /// The accessibility hub's counters.
    pub access: AccessReport,
    /// Typed inputs the tracker made.
    pub inputs_typed: u64,
    /// Events of the person's input kept while the graphics restarted, and given on in order after it.
    pub inputs_kept: u64,
    /// Requests of assistive tools taken from the hub.
    pub access_requests: u64,
    /// Argus observations lost to a full diagnostic queue.
    pub argus_observations_dropped: u64,
    /// Windows whose tree could not be attached to the platform, and the first reason.
    pub attach_refused: u64,
    /// The first attach or frame refusal's code, when there was one.
    pub access_code: Option<&'static str>,
    /// Windows the heartbeat could not watch.
    pub watch_refused: u64,
    /// Beats published.
    pub beats: u64,
    /// Beats later than the port's gap bound.
    pub overdue_beats: u64,
    /// Present stalls recorded.
    pub present_stalls: u64,
    /// Whether the shutdown was settled: every claim, nothing in flight, the device destroyed, every window gone.
    pub settled: bool,
    /// Whether the ring's shutdown marker was written.
    pub ring_marked: bool,
    /// The settled shutdown event read from the program's local recorder.
    pub shutdown_event: Option<DiagEvent>,
    /// What the watcher answered; `None` when the shutdown was not settled and nothing was asked.
    pub watcher: Option<WatcherAck>,
    /// Windows the program opened, by kind.
    pub windows: KindCounts,
    /// Windows that were destroyed before the shutdown began.
    pub windows_closed_early: u64,
    /// Keys the window crate gave out twice in this run. Must be 0.
    pub key_reuse: u64,
    /// Whether every window that was open when the plan's last close ran presented a frame after it; `None` when no
    /// [`Action::AwaitSurvivors`] finished.
    pub survivors_presented: Option<bool>,
    /// Detached windows refused by the presenter and steps naming a missing window or baseline.
    pub plan_refused: u64,
    /// Whether every step of the plan ran.
    pub plan_done: bool,
    /// The most claims the owner's ledger held open at once, sampled as each window was created.
    pub claims_peak: u64,
    /// Claims the owner's one ledger admitted in the run.
    pub ledger_admitted: u64,
    /// Device generations the owner's ledger bound in the run: 1, plus one for each replacement after a loss.
    pub ledger_generations: u64,
}

/// How the program ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProgramOutcome {
    /// The kind, with its exit code.
    pub kind: ExitKind,
    /// The code of the refusal or error behind it, when there is one.
    pub detail: Option<&'static str>,
    /// What was counted; `None` when the loop did not run.
    pub report: Option<ProgramReport>,
    /// Set when the end is [`ExitKind::DeviceUnavailable`]: the typed, readable state (AC214-9).
    pub unavailable: Option<UnavailableState>,
}

impl ProgramOutcome {
    fn without_loop(kind: ExitKind, detail: Option<&'static str>) -> Self {
        Self {
            kind,
            detail,
            report: None,
            unavailable: None,
        }
    }

    /// The last line a binary prints. No content: names, codes and numbers.
    pub fn line(&self) -> String {
        let mut line = format!(
            "HSK_SHELL_END kind={} code={} detail={}",
            self.kind.name(),
            self.kind.code(),
            self.detail.unwrap_or("none")
        );
        if let Some(report) = &self.report {
            line.push_str(&format!(
                " windows_created={} windows_destroyed={} quiet_broken={} frames_presented={} frames_failed={} beats={} \
                 access_updates={} attach_refused={} settled={} ring_marked={} watcher={} windows_opened={} key_reuse={} \
                 device_losses={} device_rebinds={} windows_rebound={} windows_unrecovered={} windows_left={} finish_refused={}",
                report.run.windows_created,
                report.run.windows_destroyed,
                report.run.quiet_broken,
                report.present.frames_presented,
                report.present.frames_failed,
                report.beats,
                report.access.updates_sent,
                report.attach_refused,
                report.settled,
                report.ring_marked,
                report.watcher.map_or("not_asked", WatcherAck::name),
                report.windows.total(),
                report.key_reuse,
                report.present.device_losses,
                report.present.device_rebinds,
                report.present.windows_rebound,
                report.present.windows_unrecovered,
                report.run.windows_left,
                report.present.finish_refused
            ));
        }
        line
    }
}

/// Whether `authority` still permits new graphics work; `None` once the shutdown let it go.
fn permission(authority: Option<&IssuedAuthority>) -> Result<(), &'static str> {
    let authority = authority.ok_or(Denial::ShutDown.code())?;
    authority.admit().map(|_| ()).map_err(Denial::code)
}

/// Open the device under `authority` and run the shell until it closes. The only place the device is opened.
///
/// The ring writer in `config` is the heartbeat's. `watcher` is asked to acknowledge only when the shutdown settled and no typed failure ended the run.
pub fn run_program(
    config: ProgramConfig,
    authority: IssuedAuthority,
    watcher: Box<dyn ShutdownWatcher>,
) -> ProgramOutcome {
    let launched_by_operator = config.launched_by_operator && config.class == WindowClass::Operator;
    if let Err(denied) = permission(Some(&authority)) {
        return ProgramOutcome::without_loop(ExitKind::NoDeviceAuthority, Some(denied));
    }
    let mut quota = authority.installation().map(|installation| WindowQuota::of(&installation));
    let policy = quota.as_mut().map_or(QuotaPolicy::Unavailable, |quota| quota.for_windows(1));
    let present = PresentConfig::new(policy, MODULE);
    let app = Rc::new(ProgramApp::new(config, authority, quota, watcher));
    let host = match PresentHost::open(present, app.gpu.sink(), app.clone()) {
        Ok(host) => host,
        Err(reason) => {
            app.record_gpu(true);
            return ProgramOutcome {
                unavailable: Some(UnavailableState::at_start(reason)),
                ..ProgramOutcome::without_loop(ExitKind::DeviceUnavailable, Some(reason.key()))
            };
        }
    };
    let loop_config = LoopConfig {
        launched_by_operator,
        ..LoopConfig::default()
    };
    let run = handshake_shell_window::run(loop_config, host.clone());
    let present = host.report();
    // A failed drain or loop startup bypasses LoopEnding. Preserve counters and the writer
    // without authorizing a clean marker. The owner's last drop can still report a device leak.
    if app.ended.get().is_none() {
        app.ended.set(Some(app.stop_heartbeat(host.owner().counters())));
    }
    drop(host);
    app.record_gpu(true);
    app.outcome(run, present)
}

/// What the program kept at the end of the loop, for its report.
#[derive(Clone, Copy, Default)]
struct Ended {
    settled: bool,
    ring_marked: bool,
    watcher: Option<WatcherAck>,
    beats: u64,
    overdue_beats: u64,
    present_stalls: u64,
    ledger_admitted: u64,
    ledger_generations: u64,
}

#[derive(Clone, Copy, Default)]
struct Counts {
    inputs_typed: u64,
    inputs_kept: u64,
    access_requests: u64,
    argus_observations_dropped: u64,
    attach_refused: u64,
    watch_refused: u64,
    plan_refused: u64,
    claims_peak: u64,
}

#[derive(Clone, Copy, Default)]
struct DeferredWakes {
    notice: bool,
    tick: bool,
    argus: bool,
    restarting: bool,
}

struct ProgramApp {
    config: Config,
    /// Let go, and so revoked, when the shutdown begins.
    authority: RefCell<Option<IssuedAuthority>>,
    /// Kept until the GPU owner is gone: its memory lives as long as that.
    quota: RefCell<Option<WindowQuota>>,
    origin: Instant,
    watcher: Box<dyn ShutdownWatcher>,
    ring: RefCell<Option<DiagRingWriterV2>>,
    recorder: TypedRecorder,
    gpu: GpuDiagnostics,
    observation_ring: RefCell<Option<DeviceLossRing>>,
    gpu_notice_requested: Cell<bool>,
    heartbeat: RefCell<Option<ShellHeartbeat<RingHeartbeat>>>,
    access: RefCell<Accessibility>,
    argus: RefCell<Option<Argus>>,
    content: RefCell<Option<ContentInstaller>>,
    /// Waiting for the root window, then in `host`.
    parts: RefCell<Vec<Box<dyn Part>>>,
    keeper: RefCell<Option<Box<dyn WindowKeeper>>>,
    shortcuts: Rc<RefCell<Shortcuts>>,
    menus: MenuSource,
    backend: Option<Rc<Backend>>,
    host: RefCell<Option<PartHost>>,
    host_title: RefCell<String>,
    deferred: Cell<DeferredWakes>,
    access_ready: Arc<AtomicBool>,
    input: RefCell<InputTracker>,
    restarting: RefCell<Restarting>,
    notice: RefCell<Option<WakeLane>>,
    tick: RefCell<Option<WakeLane>>,
    started: Cell<Option<Instant>>,
    root: Cell<Option<WindowKey>>,
    ending: Cell<bool>,
    failure: Cell<Option<ExitKind>>,
    detail: Cell<Option<&'static str>>,
    access_code: Cell<Option<&'static str>>,
    commands: Cell<u64>,
    counts: Cell<Counts>,
    ended: Cell<Option<Ended>>,
    book: RefCell<WindowBook>,
    /// Opens awaiting attachment or retirement, with each window's title for its accessibility tree.
    pending: RefCell<BTreeMap<WindowKey, String>>,
    /// Windows the presenter has created with a surface.
    created: RefCell<Vec<WindowKey>>,
    plan: RefCell<VecDeque<Action>>,
    /// (window number, frames the queue took) of the windows that stayed open at the last close of the plan.
    baseline: RefCell<Option<Vec<(u64, u64)>>>,
    survivors: Cell<Option<bool>>,
    unavailable: Cell<Option<UnavailableState>>,
    /// Windows the book had closed when the shutdown began: the rest were closed before it.
    closed_at_shutdown: Cell<u64>,
}

struct Config {
    title: String,
    size: LogicalSize,
    class: WindowClass,
    launched_by_operator: bool,
    placement: Option<Placement>,
    end_after: EndAfter,
}

impl ProgramApp {
    fn new(
        config: ProgramConfig,
        authority: IssuedAuthority,
        quota: Option<WindowQuota>,
        watcher: Box<dyn ShutdownWatcher>,
    ) -> Self {
        let ProgramConfig {
            title,
            size,
            class,
            launched_by_operator,
            placement,
            ring,
            end_after,
            plan,
            argus,
            content,
            parts,
            keeper,
            shortcuts,
            menus,
            backend,
        } = config;
        let origin = Instant::now();
        Self {
            config: Config {
                title,
                size,
                class,
                launched_by_operator,
                placement,
                end_after,
            },
            authority: RefCell::new(Some(authority)),
            quota: RefCell::new(quota),
            origin,
            watcher,
            ring: RefCell::new(ring),
            recorder: TypedRecorder::default(),
            gpu: GpuDiagnostics::default(),
            observation_ring: RefCell::new(None),
            gpu_notice_requested: Cell::new(false),
            heartbeat: RefCell::new(None),
            access: RefCell::new(Accessibility::new()),
            argus: RefCell::new(argus),
            content: RefCell::new(content),
            parts: RefCell::new(parts),
            keeper: RefCell::new(Some(keeper)),
            shortcuts,
            menus,
            backend,
            host: RefCell::new(None),
            host_title: RefCell::default(),
            deferred: Cell::default(),
            access_ready: Arc::new(AtomicBool::new(false)),
            input: RefCell::new(InputTracker::new()),
            restarting: RefCell::default(),
            notice: RefCell::new(None),
            tick: RefCell::new(None),
            started: Cell::new(None),
            root: Cell::new(None),
            ending: Cell::new(false),
            failure: Cell::new(None),
            detail: Cell::new(None),
            access_code: Cell::new(None),
            commands: Cell::new(0),
            counts: Cell::new(Counts::default()),
            ended: Cell::new(None),
            book: RefCell::new(WindowBook::default()),
            pending: RefCell::new(BTreeMap::new()),
            created: RefCell::new(Vec::new()),
            plan: RefCell::new(plan.into()),
            baseline: RefCell::new(None),
            survivors: Cell::new(None),
            unavailable: Cell::new(None),
            closed_at_shutdown: Cell::new(0),
        }
    }

    fn count(&self, change: impl FnOnce(&mut Counts)) {
        let mut counts = self.counts.get();
        change(&mut counts);
        self.counts.set(counts);
    }

    /// The next command's number.
    fn next_id(&self) -> u64 {
        let id = self.commands.get() + 1;
        self.commands.set(id);
        id
    }

    /// The next command's source: the shell itself, numbered.
    fn source(&self) -> CommandSource {
        CommandSource::host(self.next_id())
    }

    /// The first failure ends the program: shutdown begins, and the kind is what the program ends with.
    fn fail(&self, shell: &Shell<'_>, kind: ExitKind, detail: &'static str) {
        if self.failure.get().is_none() {
            self.failure.set(Some(kind));
            self.detail.set(Some(detail));
        }
        self.end(shell, i32::from(kind.code()));
    }

    fn end(&self, shell: &Shell<'_>, exit_code: i32) {
        if !self.ending.replace(true) {
            if let Some(host) = self.host.borrow().as_ref() {
                host.ending();
            }
            let _ = shell.shutdown(exit_code);
        }
    }

    fn follow_input(&self, control: &Control, event: &Event) -> Vec<InputEvent> {
        let (typed, requests) = {
            let mut input = self.input.borrow_mut();
            let typed = input.feed(control.now(), event);
            (typed, input.take_requests())
        };
        let count = u64::try_from(typed.len()).unwrap_or(u64::MAX);
        self.count(|counts| counts.inputs_typed = counts.inputs_typed.saturating_add(count));
        for (window, request) in requests {
            let _ = control.command(&self.source(), window, request.command());
        }
        typed
    }

    /// Put the parts into the root window.
    fn open_parts(&self, shell: &Shell<'_>, window: WindowKey, title: &str) -> Result<(), &'static str> {
        let parts = std::mem::take(&mut *self.parts.borrow_mut());
        if parts.is_empty() {
            return Ok(());
        }
        let keeper = self.keeper.borrow_mut().take().unwrap_or_else(|| Box::new(NoKeeper));
        let backend = self.backend.clone().ok_or("parts.no_backend")?;
        let lane = || shell.control().open_wake_lane().map_err(WakeRefused::code);
        let lanes = [lane()?, lane()?, lane()?];
        *self.host.borrow_mut() = Some(PartHost::open(shell, window, parts, keeper, self.shortcuts.clone(), self.menus.clone(), backend, lanes)?);
        title.clone_into(&mut self.host_title.borrow_mut());
        Ok(())
    }

    /// Give the parts what the window got, and tell assistive tools what the last frame showed.
    fn follow_parts(&self, shell: &Shell<'_>, event: &Event, typed: &[InputEvent]) {
        let close = {
            let host = self.host.borrow();
            let Some(host) = host.as_ref() else {
                return;
            };
            let close = host.event(shell, event, typed, &self.input);
            if let Some(frame) = host.accessibility(&self.host_title.borrow()) {
                if let Err(refusal) = self.access.borrow_mut().update(host.window(), frame) {
                    self.access_code.set(self.access_code.get().or(Some(refusal.code())));
                }
            }
            close.then(|| host.window())
        };
        if let Some(window) = close {
            self.close_requested(shell, window);
        }
    }

    fn started(&self, shell: &Shell<'_>) {
        let control = shell.control();
        self.started.set(Some(Instant::now()));
        // The heartbeat first: a watcher must see the loop from its first turn.
        let (sink, observation_ring) = RingHeartbeat::new(self.ring.borrow_mut().take());
        match ShellHeartbeat::open(control, self.origin, sink) {
            Ok(heartbeat) => match heartbeat.start() {
                Ok(()) => {
                    *self.heartbeat.borrow_mut() = Some(heartbeat);
                    *self.observation_ring.borrow_mut() = Some(observation_ring);
                }
                Err(_) => {
                    *self.ring.borrow_mut() = heartbeat.into_sink().into_ring();
                    self.fail(shell, ExitKind::HeartbeatRefused, "heartbeat.start_refused");
                    return;
                }
            },
            Err((refused, sink)) => {
                *self.ring.borrow_mut() = sink.into_ring();
                self.fail(shell, ExitKind::HeartbeatRefused, refused.code());
                return;
            }
        }
        // The notice lane services independent accessibility requests and GPU observations.
        let (notice, tick) = match (control.open_wake_lane(), control.open_wake_lane()) {
            (Ok(notice), Ok(tick)) => (notice, tick),
            (Err(refused), _) | (_, Err(refused)) => {
                self.fail(shell, ExitKind::LoopFailed, refused.code());
                return;
            }
        };
        let waker = notice.waker();
        let access_ready = self.access_ready.clone();
        self.access.borrow_mut().set_notifier(move || {
            access_ready.store(true, Ordering::Release);
            let _ = waker.wake(NOTICE);
        });
        *self.notice.borrow_mut() = Some(notice);
        *self.tick.borrow_mut() = Some(tick);
        if let Some(adapter) = self.argus.borrow_mut().as_mut() {
            match control.open_wake_lane() {
                Ok(lane) => adapter.start(lane),
                Err(refused) => {
                    self.fail(shell, ExitKind::LoopFailed, refused.code());
                    return;
                }
            }
        }
        self.record_gpu(false);
        self.arm_tick();
        self.open_root(shell);
    }

    fn request_gpu_notice(&self) {
        if self.gpu_notice_requested.get() || !self.gpu.pending() {
            return;
        }
        if let Some(lane) = self.notice.borrow().as_ref() {
            self.gpu_notice_requested.set(lane.request(NOTICE, Duration::ZERO).is_ok());
        }
    }

    fn record_gpu(&self, close: bool) {
        self.gpu.drain(close, &self.recorder, self.origin, |row| self.publish_gpu(row));
    }

    fn publish_gpu(&self, row: Observation) {
        if let Some(ring) = self.observation_ring.borrow().as_ref() {
            ring.publish_gpu(row);
        } else if let (Some(ring), Some(event)) =
            (self.ring.borrow().as_ref(), DiagEventV2::ordinary(row.event()))
        {
            let _ = ring.write(event);
        }
    }

    fn open_root(&self, shell: &Shell<'_>) {
        let control = shell.control();
        let placement = self.config.placement.unwrap_or_else(|| {
            control
                .monitors()
                .into_iter()
                .find(|monitor| monitor.primary)
                .map_or(Placement::System, |monitor| Placement::Centered(monitor.key))
        });
        let spec = WindowSpec {
            title: self.config.title.clone(),
            inner: self.config.size,
            min_inner: None,
            placement,
            class: self.config.class,
        };
        if let Some(window) = self.open_window(shell, WindowKind::Root, spec) {
            self.root.set(Some(window));
        }
    }

    /// Open a window of `kind` through the presenter, and enter it in the book: a key used twice ends the program.
    fn open_window(&self, shell: &Shell<'_>, kind: WindowKind, spec: WindowSpec) -> Option<WindowKey> {
        let title = spec.title.clone();
        if let Some(quota) = self.quota.borrow_mut().as_mut() {
            let windows = u32::try_from(self.book.borrow().live_keys().len()).unwrap_or(u32::MAX);
            shell.owner().set_policy(quota.for_windows(windows.saturating_add(1)));
        }
        match shell.open_window(&self.source(), spec) {
            Ok(window) => {
                if self.book.borrow_mut().opened(window, kind) {
                    self.pending.borrow_mut().insert(window, title);
                    Some(window)
                } else {
                    self.fail(shell, ExitKind::LoopFailed, "window.key_reused");
                    None
                }
            }
            Err(refusal) => {
                self.fail(shell, ExitKind::NoWindow, refusal.code());
                None
            }
        }
    }

    fn open_detached(&self, shell: &Shell<'_>, detached: &DetachedSpec) {
        let spec = WindowSpec {
            title: detached.title.clone(),
            inner: detached.size,
            min_inner: None,
            placement: Placement::System,
            class: WindowClass::Quiet,
        };
        let _ = self.open_window(shell, detached.kind(), spec);
    }

    /// Close one detached window: its tree lets go, then the presenter releases its surface and claim and destroys it.
    /// The other windows are not touched.
    fn close_detached(&self, shell: &Shell<'_>, window: WindowKey) -> Result<(), Refusal> {
        if let Some(adapter) = self.argus.borrow_mut().as_mut() {
            adapter.close(window);
        }
        self.access.borrow_mut().close(window);
        shell.close_window(window)
    }

    /// The (window number, frames the queue took) of every open window the presenter is not closing.
    fn presenting(&self, shell: &Shell<'_>) -> Vec<(u64, u64)> {
        let live = self.book.borrow().live_keys();
        live.into_iter()
            .filter_map(|window| {
                let presentation = shell.presentation(window)?;
                (!presentation.closing).then(|| {
                    let taken = presentation.progress.map_or(0, |progress| progress.presented);
                    (window.number(), taken)
                })
            })
            .collect()
    }

    /// One step of the plan; whether it is finished.
    fn plan_step(&self, shell: &Shell<'_>, action: &Action) -> bool {
        match action {
            Action::Open(spec) => {
                self.open_detached(shell, spec);
                true
            }
            Action::CloseDetached(n) => {
                let target = self.book.borrow().detached(*n);
                let Some(window) = target else {
                    self.count(|counts| counts.plan_refused += 1);
                    return true;
                };
                // A close must not free a claim ahead of an earlier open still queued for admission.
                if !self.pending.borrow().is_empty() {
                    return false;
                }
                if !self.book.borrow().live_keys().contains(&window) || !self.created.borrow().contains(&window) {
                    self.count(|counts| counts.plan_refused += 1);
                    return true;
                }
                let others: Vec<(u64, u64)> = self
                    .presenting(shell)
                    .into_iter()
                    .filter(|(number, _)| *number != window.number())
                    .collect();
                let _ = self.close_detached(shell, window);
                // The windows that stay are asked for a frame: idle windows draw nothing, so this is what shows that the
                // close did not take their surfaces, claims or the device with it.
                for (number, _) in &others {
                    let _ = shell.damage(WindowKey::from_number(*number));
                }
                *self.baseline.borrow_mut() = Some(others);
                true
            }
            Action::AwaitCreated(windows) => self.created.borrow().len() >= *windows,
            Action::AwaitDeviceLoss => shell.report().device_losses > 0,
            Action::AwaitPresented(frames) => shell.report().frames_presented >= *frames,
            Action::AwaitSurvivors => {
                let Some(before) = self.baseline.borrow().clone() else {
                    self.count(|counts| counts.plan_refused += 1);
                    return true;
                };
                if survivors_presented(&before, &self.presenting(shell)) {
                    self.survivors.set(Some(true));
                    true
                } else {
                    false
                }
            }
        }
    }

    /// The plan, in order, as far as each step allows.
    fn run_plan(&self, shell: &Shell<'_>) {
        loop {
            let next = self.plan.borrow().front().cloned();
            let Some(action) = next else {
                break;
            };
            if !self.plan_step(shell, &action) {
                break;
            }
            self.plan.borrow_mut().pop_front();
        }
    }

    fn arm_tick(&self) {
        let asked = self.config.end_after;
        if asked.time.is_some() || asked.frames_presented.is_some() || !self.plan.borrow().is_empty() {
            if let Some(lane) = self.tick.borrow().as_ref() {
                let _ = lane.request(TICK, TICK_EVERY);
            }
        }
    }

    /// The presenter refused the window, or could not give it back after a lost device.
    fn refused(&self, shell: &Shell<'_>, window: WindowKey, error: PresentError) {
        if self.root.get() == Some(window) {
            return self.fail(shell, ExitKind::NoWindow, error.code());
        }
        self.count(|counts| counts.plan_refused += 1);
        // Without a slot the presenter requests destruction directly. Only Destroyed confirms it.
        if let Err(refusal) = self.close_detached(shell, window) {
            self.pending.borrow_mut().remove(&window);
            self.fail(shell, ExitKind::NoWindow, refusal.code());
        }
    }

    /// A window exists, hidden: its tree reaches the platform before it is first shown.
    fn created(&self, shell: &Shell<'_>, window: WindowKey) {
        // Refused already: [`ShellApp::on_ready`] says so next.
        if shell.presentation(window).is_none() {
            return;
        }
        let title = self.pending.borrow_mut().remove(&window);
        let control = shell.control();
        let attached = self.access.borrow_mut().attach(control, window);
        if let Err(refusal) = attached {
            self.count(|counts| counts.attach_refused += 1);
            self.access_code.set(self.access_code.get().or(Some(refusal.code())));
        }
        let kind = self.book.borrow().kind_of(window);
        self.created.borrow_mut().push(window);
        let usage = shell.owner().usage();
        self.count(|counts| counts.claims_peak = counts.claims_peak.max(usage.open_claims));
        let title = title.unwrap_or_else(|| self.config.title.clone());
        let group = match kind {
            Some(kind) if kind != WindowKind::Root => format!("{SHELL_FRAME_NAME} {}", kind.name()),
            _ => SHELL_FRAME_NAME.to_owned(),
        };
        self.restarting.borrow_mut().opened(window, &title);
        let frame = self
            .argus
            .borrow_mut()
            .as_mut()
            .and_then(|adapter| adapter.open(window, kind?, &title))
            .unwrap_or_else(|| SemanticFrame::named_group(&title, &group));
        let given = self.access.borrow_mut().update(window, frame);
        if let Err(refusal) = given {
            if let Some(adapter) = self.argus.borrow().as_ref() {
                adapter.retire();
            }
            self.access_code.set(self.access_code.get().or(Some(refusal.code())));
        }
        if kind == Some(WindowKind::Root) && !self.parts.borrow().is_empty() {
            if let Err(detail) = self.open_parts(shell, window, &title) {
                self.fail(shell, ExitKind::NoWindow, detail);
            }
            return;
        }
        // A window whose content was refused is never shown as the cleared frame in its place.
        if let (Some(install), Some(kind)) = (self.content.borrow_mut().as_mut(), kind) {
            if let Err(refusal) = install(shell, window, kind) {
                let detail = match refusal {
                    ContentRefusal::AlreadyInstalled => "content.already_installed",
                    ContentRefusal::Window(refusal) => refusal.code(),
                };
                self.fail(shell, ExitKind::NoWindow, detail);
            }
        }
    }

    /// Show a window that can draw, without activation.
    fn show(&self, shell: &Shell<'_>, window: WindowKey) {
        let control = shell.control();
        // The root of an Operator-launched product takes the focus once, with the launch authority; every other show
        // is quiet. `take_launch_source` gives the launch once, so no second window can be activated by it.
        let launch = (self.config.launched_by_operator && self.root.get() == Some(window))
            .then(|| control.take_launch_source(self.next_id()))
            .flatten();
        let shown = match launch {
            Some(launch) => control.command(&launch, window, WindowCommand::Show { activate: true }),
            None => control.command(&self.source(), window, WindowCommand::Show { activate: false }),
        };
        if let Err(refusal) = shown {
            self.fail(shell, ExitKind::NoWindow, refusal.code());
        }
    }

    fn close_requested(&self, shell: &Shell<'_>, window: WindowKey) {
        if self.root.get() == Some(window) {
            // A part with unsaved work asks the person first.
            if self.host.borrow().as_ref().is_none_or(|host| host.may_close(shell, &self.input)) {
                self.end(shell, 0);
            }
        } else {
            // Another window of the program: its tree lets go first, then the presenter closes it.
            let _ = self.close_detached(shell, window);
        }
    }

    /// The heartbeat's turn for every event; a window that presents is watched from its creation.
    fn beat(&self, shell: &Shell<'_>, event: &Event) {
        let heartbeat = self.heartbeat.borrow();
        if let Some(heartbeat) = heartbeat.as_ref() {
            if heartbeat.on_shell_event(shell, event).is_err() {
                self.count(|counts| counts.watch_refused += 1);
            }
        }
    }

    /// Nothing an assistive tool asked for is carried out while no window can show what it did: the requests stay in the
    /// hub, in order.
    fn take_access_requests(&self, shell: &Shell<'_>) {
        if self.restarting.borrow().under_way() || !self.access_ready.swap(false, Ordering::AcqRel) {
            return;
        }
        let taken = self.access.borrow_mut().take_requests(shell.control().now());
        if let Some(adapter) = self.argus.borrow_mut().as_mut() {
            for request in &taken {
                adapter.apply(shell, &mut self.access.borrow_mut(), request);
            }
        }
        let mut close = None;
        if let Some(host) = self.host.borrow().as_ref() {
            for request in &taken {
                if host.request(shell, request, &self.input) {
                    close = Some(host.window());
                }
            }
        }
        if let Some(window) = close {
            self.close_requested(shell, window);
        }
        let taken = u64::try_from(taken.len()).unwrap_or(u64::MAX);
        self.count(|counts| counts.access_requests = counts.access_requests.saturating_add(taken));
    }

    fn tick(&self, shell: &Shell<'_>) {
        self.run_plan(shell);
        let asked = self.config.end_after;
        let timed_out = match (asked.time, self.started.get()) {
            (Some(time), Some(started)) => started.elapsed() >= time,
            _ => false,
        };
        let framed = asked
            .frames_presented
            .is_some_and(|frames| shell.report().frames_presented >= frames);
        if timed_out || framed {
            self.end(shell, 0);
        } else {
            self.arm_tick();
        }
    }

    fn stop_heartbeat(&self, ledger: LedgerCounters) -> Ended {
        let mut ended = Ended {
            ledger_admitted: ledger.admitted,
            ledger_generations: ledger.generations,
            ..Ended::default()
        };
        if let Some(heartbeat) = self.heartbeat.borrow_mut().take() {
            heartbeat.stop();
            let counters = heartbeat.counters();
            ended.beats = counters.beats;
            ended.overdue_beats = counters.overdue_beats;
            ended.present_stalls = counters.present_stalls;
            *self.ring.borrow_mut() = heartbeat.into_sink().into_ring();
        }
        self.observation_ring.borrow_mut().take();
        ended
    }

    /// Only LoopEnding may mark a clean shutdown and ask the watcher.
    fn ended(&self, shell: &Shell<'_>) {
        let mut ended = self.stop_heartbeat(shell.owner().counters());
        let present = shell.report();
        let run = shell.control().report();
        ended.settled = shutdown_settled(
            present.shutdown.map(|report| report.is_settled()),
            present.claims_abandoned,
            run.windows_created,
            run.windows_destroyed,
        );
        if may_acknowledge(ended.settled, self.failure.get()) {
            self.record_gpu(true);
            let nanos = u64::try_from(self.origin.elapsed().as_nanos()).unwrap_or(u64::MAX);
            let marker = DiagEvent::generic(
                DiagEventCode::Shutdown,
                DiagPhase::End,
                DiagSeverity::Info,
                0,
                0,
                ended.beats,
                0,
                0,
                nanos,
            );
            {
                let mut recording = self.recorder.lock_recording();
                recording.append_ordinary(marker);
                if let Some(ring) = self.ring.borrow().as_ref() {
                    ended.ring_marked = DiagEventV2::ordinary(marker).is_some_and(|event| ring.write(event));
                }
            }
            ended.watcher = Some(self.watcher.acknowledge_shutdown());
        } else {
            // Keep the receiver open for the owner's final retained-device report.
            self.record_gpu(false);
        }
        self.ended.set(Some(ended));
    }

    fn outcome(&self, run: Result<RunReport, LoopError>, present: PresentReport) -> ProgramOutcome {
        let run = match run {
            Ok(run) => run,
            Err(error) => return ProgramOutcome::without_loop(ExitKind::LoopFailed, Some(error.code())),
        };
        let ended = self.ended.get().unwrap_or_default();
        let counts = self.counts.get();
        let access = self.access.borrow().report();
        let input = self.input.borrow().report();
        let report = ProgramReport {
            run,
            present,
            input,
            access,
            inputs_typed: counts.inputs_typed,
            inputs_kept: counts.inputs_kept,
            access_requests: counts.access_requests,
            argus_observations_dropped: counts.argus_observations_dropped,
            attach_refused: counts.attach_refused,
            access_code: self.access_code.get(),
            watch_refused: counts.watch_refused,
            beats: ended.beats,
            overdue_beats: ended.overdue_beats,
            present_stalls: ended.present_stalls,
            settled: ended.settled,
            ring_marked: ended.ring_marked,
            shutdown_event: self.recorder.snapshot_last_n(1).pop().filter(|event| {
                event.event_code == DiagEventCode::Shutdown.as_u16()
            }),
            watcher: ended.watcher,
            windows: self.book.borrow().counts(),
            windows_closed_early: self
                .closed_at_shutdown
                .get(),
            key_reuse: self.book.borrow().reused(),
            survivors_presented: self.survivors.get(),
            plan_refused: counts.plan_refused,
            plan_done: self.plan.borrow().is_empty(),
            claims_peak: counts.claims_peak,
            ledger_admitted: ended.ledger_admitted,
            ledger_generations: ended.ledger_generations,
        };
        let kind = conclude(ended.settled, self.failure.get(), ended.watcher);
        let detail = match kind {
            ExitKind::Clean | ExitKind::WatcherNotAcknowledged => None,
            _ => self.detail.get(),
        };
        ProgramOutcome {
            kind,
            detail,
            report: Some(report),
            unavailable: self.unavailable.get(),
        }
    }
}

impl ShellApp for ProgramApp {
    fn may_claim(&self) -> Result<(), &'static str> {
        permission(self.authority.borrow().as_ref())
    }

    fn on_event(&self, shell: &Shell<'_>, event: &Event) {
        if self.restarting.borrow_mut().keep(event) {
            self.count(|counts| counts.inputs_kept += 1);
            return self.beat(shell, event);
        }
        self.handle(shell, event);
        self.restarted(shell);
    }

    fn on_ready(&self, shell: &Shell<'_>, window: WindowKey, ready: Result<(), PresentError>) {
        if self.ending.get() {
            return;
        }
        match ready {
            Ok(()) => self.show(shell, window),
            Err(error) => self.refused(shell, window, error),
        }
    }

    fn on_device(&self, shell: &Shell<'_>, event: DeviceEvent) {
        if matches!(event, DeviceEvent::Lost { .. }) {
            self.restarting.borrow_mut().began(shell.control());
        }
        self.restarted(shell);
        // The presenter recovered or gave up; what it did to the windows is in its report. When no device is left the
        // program ends with the typed, readable state and nothing else draws.
        if let Some(state) = unavailable_after(event) {
            if self.unavailable.get().is_none() {
                self.unavailable.set(Some(state));
            }
            self.fail(shell, state.end(), state.code());
        }
    }

    fn on_wake(&self, shell: &Shell<'_>, wake: &DispatchedWake<'_>) {
        if let Some(heartbeat) = self.heartbeat.borrow().as_ref() {
            if heartbeat.on_wake(wake).is_some() {
                self.request_gpu_notice();
                return;
            }
        }
        let woken = self.host.borrow().as_ref().filter(|host| host.owns(wake)).map(|host| {
            (host.window(), host.woken(shell, wake, &self.input))
        });
        if let Some((window, close)) = woken {
            if close {
                self.close_requested(shell, window);
            }
            return;
        }
        let on_lane = |lane: &RefCell<Option<WakeLane>>| {
            lane.borrow()
                .as_ref()
                .is_some_and(|lane| lane.id() == wake.lane())
        };
        let notice = on_lane(&self.notice) && wake.value() == NOTICE;
        let tick = on_lane(&self.tick) && wake.value() == TICK;
        let restarting = self.restarting.borrow().owns(wake);
        if wake.inside_host_call() {
            let mut pending = self.deferred.get();
            pending.notice |= notice;
            pending.tick |= tick;
            pending.restarting |= restarting;
            pending.argus |= !notice && !tick && !restarting;
            self.deferred.set(pending);
            return;
        }
        if notice {
            self.gpu_notice_requested.set(false);
            if self.argus.borrow().is_some() {
                if self.access_ready.load(Ordering::Acquire) {
                    // Owner callbacks run in the serialized event handler, never inside a wake.
                    for key in self.book.borrow().live_keys() {
                        let _ = shell.damage(key);
                    }
                }
            } else {
                self.take_access_requests(shell);
            }
            self.record_gpu(false);
        } else if tick {
            self.tick(shell);
        } else if restarting {
            self.tell_restarting(shell);
        } else if let Some(adapter) = self.argus.borrow_mut().as_mut() {
            if adapter.owns(wake) {
                adapter.turn(shell, &mut self.access.borrow_mut());
                adapter.record(&self.recorder, self.observation_ring.borrow().as_ref(), self.origin);
            }
        }
    }
}

impl ProgramApp {
    /// What the windows that draw again were waiting with: their own names, and the input that was kept.
    fn restarted(&self, shell: &Shell<'_>) {
        if !self.restarting.borrow().under_way() {
            return;
        }
        let named = self.restarting.borrow_mut().drawn(shell);
        for (window, title) in named {
            self.name(shell, window, title, None);
        }
        loop {
            let next = self.restarting.borrow_mut().next();
            let Some(event) = next else {
                break;
            };
            self.handle(shell, &event);
        }
        if !self.restarting.borrow().under_way() && self.access_ready.load(Ordering::Acquire) {
            if let Some(lane) = self.notice.borrow().as_ref() {
                let _ = lane.request(NOTICE, Duration::ZERO);
            }
        }
    }

    fn tell_restarting(&self, shell: &Shell<'_>) {
        let windows = self.restarting.borrow_mut().told();
        for window in windows {
            self.name(shell, window, restarting::NOTICE.to_owned(), Some(restarting::NOTICE));
        }
    }

    fn name(&self, shell: &Shell<'_>, window: WindowKey, title: String, notice: Option<&str>) {
        let _ = shell.control().command(&self.source(), window, WindowCommand::SetTitle(title));
        self.access.borrow_mut().notice(window, notice);
    }

    fn handle(&self, shell: &Shell<'_>, event: &Event) {
        let control = shell.control();
        let typed = self.follow_input(control, event);
        self.access.borrow_mut().feed(event);
        if matches!(event, Event::LoopStarted) {
            self.started(shell);
        }
        self.beat(shell, event);
        match event {
            Event::Window {
                window,
                event: WindowEvent::Created { .. },
            } => self.created(shell, *window),
            Event::Window {
                window,
                event: WindowEvent::CreateFailed { failure, .. },
            } => {
                self.pending.borrow_mut().remove(window);
                if self.root.get() == Some(*window) {
                    self.fail(shell, ExitKind::NoWindow, failure.code());
                }
            }
            Event::Window {
                window,
                event: WindowEvent::CloseRequested,
            } => self.close_requested(shell, *window),
            Event::Window {
                window,
                event: WindowEvent::Destroyed,
            } => {
                self.pending.borrow_mut().remove(window);
                self.restarting.borrow_mut().closed(*window);
                self.book.borrow_mut().closed(*window);
            }
            Event::ShutdownBegan => {
                self.authority.borrow_mut().take();
                if let Some(mut adapter) = self.argus.borrow_mut().take() {
                    self.count(|counts| counts.argus_observations_dropped = adapter.shutdown());
                    adapter.record(&self.recorder, self.observation_ring.borrow().as_ref(), self.origin);
                }
                self.closed_at_shutdown.set(self.book.borrow().closed_count());
                self.access.borrow_mut().close_all();
            }
            Event::LoopEnding => self.ended(shell),
            _ => {}
        }
        self.follow_parts(shell, event, &typed);
        if let Event::Window { window, event } = event {
            if let Some(adapter) = self.argus.borrow_mut().as_mut() {
                adapter.event(shell, &mut self.access.borrow_mut(), *window, event);
            }
            if matches!(event, WindowEvent::FrameDue { .. }) {
                if self.argus.borrow().is_some() {
                    self.take_access_requests(shell);
                }
                // The presenter has already handled this ticket. Never query the owner on a beat.
                self.gpu.presented(
                    shell.report().frames_presented,
                    shell.owner(),
                    &self.recorder,
                    self.origin,
                    |row| self.publish_gpu(row),
                );
            }
        }
        // A modal content callback can dispatch wakes while the tree is borrowed. Re-arm each
        // affected lane once after leaving the callback, including on an otherwise idle loop.
        let pending = self.deferred.take();
        if pending.notice {
            if let Some(lane) = self.notice.borrow().as_ref() {
                let _ = lane.request(NOTICE, Duration::ZERO);
            }
        }
        if pending.tick {
            if let Some(lane) = self.tick.borrow().as_ref() {
                let _ = lane.request(TICK, Duration::ZERO);
            }
        }
        if pending.argus {
            if let Some(adapter) = self.argus.borrow().as_ref() {
                adapter.rearm();
            }
        }
        if pending.restarting {
            self.restarting.borrow().rearm();
        }
    }
}
