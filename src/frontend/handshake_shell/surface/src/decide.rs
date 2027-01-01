//! What a window's presentation does next, decided without a window or a device: which events make the swapchain
//! stale, suspend it or damage the window, what a frame's result means, and when the presenter's own timer is due.
//!
//! Frames are damage-driven (AC214-4). A frame is drawn when the window crate hands one out, and it hands one out only
//! when something asked: the operating system exposed the window, the host or an event here damaged it, or a timer
//! armed here for a frame that is still owed came due. Input damages nothing in this slice, since nothing drawn
//! depends on it. A frame that failed is owed again; one that was presented is owed to nobody.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use handshake_shell_window::{Display, FrameOutcome, WindowEvent, WindowKey};
use handshake_vulkan_renderer::{AuthorizeRefusal, DeviceFault, PresentRefusal, PresentResult};

/// The swapchain of one window, as the presenter knows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Swap {
    /// None was made yet, or the last configuration failed.
    None,
    /// Made for the window as it was last seen.
    Ready,
    /// The window has no size: nothing is acquired until it is configured with one.
    Suspended,
    /// The window changed: configure before the next acquire.
    Stale,
}

/// What an event of the window asks of its presentation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Steps {
    /// Stop acquiring now: the window has no size (minimised).
    pub(crate) suspend: bool,
    /// Configure before the next frame: the window's size is another now, or it is back from minimised.
    pub(crate) stale: bool,
    /// Ask for a frame: what is shown no longer fits.
    pub(crate) damage: bool,
}

pub(crate) fn on_window_event(swap: Swap, event: &WindowEvent) -> Steps {
    let stale_and_damaged = Steps {
        stale: true,
        damage: true,
        ..Steps::default()
    };
    match event {
        // Recreated on the next frame, so a drag that resizes many times makes one swapchain per frame drawn.
        WindowEvent::Resized { inner, .. } if !inner.is_empty() => stale_and_damaged,
        WindowEvent::DisplayChanged {
            display: Display::Minimized,
        } => Steps {
            suspend: true,
            ..Steps::default()
        },
        WindowEvent::DisplayChanged {
            display: Display::Normal | Display::Maximized,
        } if swap != Swap::Ready => stale_and_damaged,
        // The logical size stays; a physical change follows as `Resized`.
        WindowEvent::ScaleChanged { .. } => Steps {
            damage: true,
            ..Steps::default()
        },
        _ => Steps::default(),
    }
}

/// How one frame went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tried {
    /// The queue took the present.
    Shown(PresentResult),
    /// No frame: configuring, acquiring or presenting was refused.
    Refused(PresentRefusal),
    /// The swapchain's images cannot be cleared.
    NotClearable,
}

/// When to try a frame again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Again {
    No,
    /// At once: the frame is owed and nothing has to pass first.
    Now,
    /// After a while: no image is free yet, or the window's old swapchain is still ending.
    After(Duration),
}

/// What the presenter does after a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct After {
    pub(crate) outcome: FrameOutcome,
    pub(crate) stale: bool,
    pub(crate) new_surface: bool,
    pub(crate) again: Again,
    /// Not retried on its own: recorded as the window's error.
    pub(crate) stop: bool,
    /// The device is lost: the presenter recovers it (`recovery.rs`) and every window draws again after it.
    pub(crate) lost: bool,
}

/// How long after an acquire found no free image the frame is tried again. FIFO at 60 Hz frees one each 16.7 ms.
pub(crate) const NOT_READY_RETRY: Duration = Duration::from_millis(4);

/// How long after the window still had another surface's swapchain (a lost device's, ending) it is tried again.
pub(crate) const WINDOW_IN_USE_RETRY: Duration = Duration::from_millis(50);

/// Frames failing in a row before the window asks for none on its own.
pub(crate) const MAX_FAILURES: u32 = 8;

/// Acquires in a row that found no free image before the window asks for none on its own: about a second of retries,
/// sixty vertical blanks at 60 Hz in which the presentation engine kept every image.
pub(crate) const MAX_NOT_READY: u32 = 250;

pub(crate) fn after_frame(tried: Tried) -> After {
    let failed = After {
        outcome: FrameOutcome::Failed,
        stale: false,
        new_surface: false,
        again: Again::No,
        stop: false,
        lost: false,
    };
    match tried {
        Tried::Shown(PresentResult::Presented) => After {
            outcome: FrameOutcome::Presented,
            ..failed
        },
        // Shown, at a size that no longer fits: drawn again at once with a swapchain that does.
        Tried::Shown(PresentResult::Suboptimal) => After {
            outcome: FrameOutcome::Presented,
            stale: true,
            again: Again::Now,
            ..failed
        },
        Tried::Shown(PresentResult::OutOfDate)
        | Tried::Refused(
            PresentRefusal::OutOfDate | PresentRefusal::NoSwapchain | PresentRefusal::RecordAborted,
        ) => After {
            stale: true,
            again: Again::Now,
            ..failed
        },
        Tried::Shown(PresentResult::SurfaceLost) | Tried::Refused(PresentRefusal::SurfaceLost) => {
            After {
                new_surface: true,
                again: Again::Now,
                ..failed
            }
        }
        Tried::Refused(PresentRefusal::NotReady) => After {
            again: Again::After(NOT_READY_RETRY),
            ..failed
        },
        // As many frames unfinished as the claim may have: a slow device while the swapchain is replaced frame after
        // frame, so that no acquire holds the window back. The image this frame had is spent.
        Tried::Refused(PresentRefusal::NotAuthorized(AuthorizeRefusal::InFlightLimit { .. })) => After {
            stale: true,
            again: Again::After(NOT_READY_RETRY),
            ..failed
        },
        Tried::Refused(PresentRefusal::WindowInUse) => After {
            again: Again::After(WINDOW_IN_USE_RETRY),
            ..failed
        },
        // The window has no size after all: nothing to show until it has one, which configures it again.
        Tried::Refused(PresentRefusal::Suspended) => After {
            outcome: FrameOutcome::Unchanged,
            ..failed
        },
        // A lost device is recovered, not stopped on (AC214-9): the window draws again once it has a surface on the
        // device that replaced it, so nothing is retried on its own meanwhile.
        Tried::Refused(
            PresentRefusal::Device(DeviceFault::Lost { .. })
            | PresentRefusal::NotAuthorized(AuthorizeRefusal::Lost { .. }),
        ) => After {
            lost: true,
            ..failed
        },
        Tried::NotClearable
        | Tried::Refused(
            PresentRefusal::FormatUnsupported
            | PresentRefusal::Foreign
            | PresentRefusal::Released
            | PresentRefusal::NotAuthorized(_)
            | PresentRefusal::Device(_),
        ) => After {
            stop: true,
            ..failed
        },
    }
}

/// Whether a frame only waited for the device or the presentation engine: not a failure, and bounded by
/// [`MAX_NOT_READY`].
pub(crate) fn waited(tried: Tried) -> bool {
    matches!(
        tried,
        Tried::Refused(
            PresentRefusal::NotReady | PresentRefusal::NotAuthorized(AuthorizeRefusal::InFlightLimit { .. })
        )
    )
}

/// Extra frames a window may draw after its swapchain was replaced, without
/// `VK_EXT_swapchain_maintenance1`: the owner ends the old one once a present of the new one is proven ended by the
/// re-acquire of its image, which takes at most one acquire more than the swapchain has images when they come back in
/// order, and twice that otherwise. The burst is bounded: an idle window stops drawing after it.
pub(crate) fn retire_frames(images: u32) -> u32 {
    images.saturating_mul(2).saturating_add(2)
}

/// How long after a look at the owner the next one is due, for the `step`-th look in a row: 8 ms doubling to 512 ms.
pub(crate) fn poll_delay(step: u32) -> Duration {
    Duration::from_millis(8 << step.min(6))
}

/// Looks at the owner in a row before the presenter stops looking on its own (about 10 s).
pub(crate) const POLL_LOOKS: u32 = 24;

/// How long the presenter waits between frames it draws only to end an old swapchain.
pub(crate) const RETIRE_FRAME_DELAY: Duration = Duration::from_millis(16);

/// How long a closing window's presents may take to be proven ended, without `VK_EXT_swapchain_maintenance1`, before
/// its surface is released all the same and kept with its window until the owner closes (MT-214 SF-2): one present on a
/// new swapchain, a few vertical blanks at most, and the acquire that brings its image back. The presenter's looks run
/// meanwhile (8 ms doubling), and nothing waits for the device.
pub(crate) const PROVE_WINDOW: Duration = Duration::from_secs(2);

/// How long a shutdown lets the claims of released windows settle before the owner closes (MT-214 E9-F1): the owner
/// reports what it still holds at its close, once, so a claim settled after the close stays in that report as open.
/// Only while no window ended its proof unproven (see [`settle_window`]).
pub(crate) const SETTLE_WINDOW: Duration = Duration::from_millis(500);

/// How long a shutdown lets the presents of every window with a surface be proven ended, without
/// `VK_EXT_swapchain_maintenance1`, before the surfaces are released (MT-214 E9-F1). One deadline shared by all windows,
/// begun together: the loop's thread waits here, so it is shorter than [`PROVE_WINDOW`], which a closing window keeps
/// asynchronously. Measured proofs took 12 to 25 ms per window and 31 ms for two. The deadline bounds the pauses
/// between looks, not each call: a swapchain creation or a look at the owner that blocks is not interrupted, so a
/// shutdown can end later than this by that call. The clock starts before the first creation.
pub(crate) const SHUTDOWN_PROVE_WINDOW: Duration = Duration::from_secs(1);

/// The longest a proof may be given, whatever `PresentConfig::shutdown_prove_window` says (MT-214 E9-F1 F2): an absurd
/// setting (`Duration::MAX`) would overflow `Instant` arithmetic and panic, or hold the loop's thread for as long.
pub(crate) const MAX_PROVE_WINDOW: Duration = Duration::from_secs(30);

/// `window`, capped at [`MAX_PROVE_WINDOW`].
pub(crate) fn clamp_prove_window(window: Duration) -> Duration {
    window.min(MAX_PROVE_WINDOW)
}

/// When a proof begun at `now` must be over: `window` (capped) later, never a panic; where the clock cannot hold that
/// instant, `now` itself, which ends the proof at its first look.
pub(crate) fn proof_deadline(now: Instant, window: Duration) -> Instant {
    now.checked_add(clamp_prove_window(window)).unwrap_or(now)
}

/// Whether a shutdown's proof gave up: the shared wait ended at its limit, or any proof ended at its own deadline (a
/// window's own deadline can fire before the shared wait's look, MT-214 E9-F1 F3).
pub(crate) fn proof_gave_up(wait_gave_up: bool, ended_at_deadline: u64) -> bool {
    wait_gave_up || ended_at_deadline > 0
}

/// The pause between two looks while a shutdown waits for proofs or for claims to settle.
pub(crate) const PROVE_STEP: Duration = Duration::from_millis(1);

/// How long a shutdown waits for claims to settle before the owner closes, given how many windows ended their proof
/// unproven: [`SETTLE_WINDOW`] while none did (a claim that is only in flight or leased settles with time), a single
/// look once one did (its claim holds a resource that no waiting releases, so waiting is dead time).
pub(crate) fn settle_window(closes_unproven: u64) -> Duration {
    if closes_unproven == 0 {
        SETTLE_WINDOW
    } else {
        Duration::ZERO
    }
}

/// What [`wait_for`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Waited {
    /// Looks made, at least one.
    pub(crate) looks: u64,
    /// How long it took, in microseconds.
    pub(crate) micros: u64,
    /// Whether it ended at its window with the last look still waiting.
    pub(crate) gave_up: bool,
}

/// Look, and look again after `step`, until a look says that nothing waits any more or `window` is over. It owns the
/// clock and the sleep: it always makes one look, never sleeps past the window, and gives up only after a look that
/// found something waiting at or after the window's end. `look` returns whether something is still waiting.
pub(crate) fn wait_for(window: Duration, step: Duration, mut look: impl FnMut() -> bool) -> Waited {
    let begun = Instant::now();
    let mut looks = 0u64;
    loop {
        looks += 1;
        let waiting = look();
        let elapsed = begun.elapsed();
        let over = !waiting || elapsed >= window;
        if over {
            return Waited {
                looks,
                micros: u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX),
                gave_up: waiting,
            };
        }
        std::thread::sleep(step.min(window - elapsed));
    }
}

/// What the presenter's own timer is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Need {
    /// A frame that is owed and waits for an image.
    Frame(WindowKey),
    /// A look at the owner: old swapchains, captures, closing windows.
    Poll,
    /// Another try to end the loop.
    Finish,
    /// Another try to replace a lost device and move the windows' claims onto it.
    Rebind,
}

/// When each need is due. The earliest one is what the presenter's wake lane is asked for.
#[derive(Debug, Default)]
pub(crate) struct Schedule {
    due: BTreeMap<Need, Instant>,
}

impl Schedule {
    /// `need` is due at `at`, or earlier when it already was.
    pub(crate) fn arm(&mut self, need: Need, at: Instant) {
        let due = self.due.entry(need).or_insert(at);
        *due = (*due).min(at);
    }

    pub(crate) fn cancel(&mut self, need: Need) {
        self.due.remove(&need);
    }

    pub(crate) fn next(&self) -> Option<Instant> {
        self.due.values().min().copied()
    }

    /// The needs due at `now`, taken out.
    pub(crate) fn take_due(&mut self, now: Instant) -> Vec<Need> {
        let due: Vec<Need> = self
            .due
            .iter()
            .filter(|(_, at)| **at <= now)
            .map(|(need, _)| *need)
            .collect();
        for need in &due {
            self.due.remove(need);
        }
        due
    }
}
