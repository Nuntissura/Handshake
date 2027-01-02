//! Presentation-only scalar motion driven by the host's monotonic clock.

use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MotionValue(f64);

impl MotionValue {
    pub fn new(value: f64) -> Option<Self> {
        value.is_finite().then_some(Self(value))
    }

    pub fn get(self) -> f64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MotionPreference {
    Normal,
    Reduced,
}

impl MotionPreference {
    /// From the saved setting "Reduce motion", which every window of the app shares.
    pub fn reduced_if(reduce_motion: bool) -> Self {
        if reduce_motion { Self::Reduced } else { Self::Normal }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MotionVisibility {
    Visible,
    Suppressed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MotionCurve {
    Linear,
    Standard,
    HandpickReveal,
}

impl MotionCurve {
    fn sample(self, elapsed_fraction: f64) -> f64 {
        let (first_x, second_x) = match self {
            Self::Linear => return elapsed_fraction,
            Self::Standard => (0.2, 0.0),
            Self::HandpickReveal => (0.0, 0.58),
        };
        let mut lower = 0.0;
        let mut upper = 1.0;
        for _ in 0..24 {
            let parameter = (lower + upper) * 0.5;
            let remaining = 1.0 - parameter;
            let x = 3.0 * remaining * remaining * parameter * first_x
                + 3.0 * remaining * parameter * parameter * second_x
                + parameter * parameter * parameter;
            if x < elapsed_fraction {
                lower = parameter;
            } else {
                upper = parameter;
            }
        }
        let parameter = (lower + upper) * 0.5;
        parameter * parameter * (3.0 - 2.0 * parameter)
    }
}

/// The MT-200 timing table for committed presentation changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MotionTiming {
    duration: Duration,
    curve: MotionCurve,
}

impl MotionTiming {
    pub const HOVER_IN: Self = Self::new(0, MotionCurve::Linear);
    pub const HOVER_OUT: Self = Self::new(80, MotionCurve::Standard);
    pub const OVERLAY_IN: Self = Self::new(100, MotionCurve::Standard);
    pub const MENU_OPEN_CLOSE: Self = Self::new(0, MotionCurve::Linear);
    pub const SETTLE: Self = Self::new(150, MotionCurve::Standard);
    pub const TAB_DOCK_PRESET_SWITCH: Self = Self::new(0, MotionCurve::Linear);
    pub const HANDPICK_COMPOSER_REVEAL: Self = Self::new(200, MotionCurve::HandpickReveal);
    pub const LIVE_DIVIDER_DRAG: Self = Self::new(0, MotionCurve::Linear);
    pub const DECORATIVE_CAP: Duration = Duration::from_millis(250);
    pub const LOOPING_PROGRESS: Duration = Duration::from_millis(1200);

    /// Retain the presenter-selected fade curve.
    pub const fn overlay_out(curve: MotionCurve) -> Self {
        Self::new(80, curve)
    }

    const fn new(milliseconds: u64, curve: MotionCurve) -> Self {
        Self {
            duration: Duration::from_millis(milliseconds),
            curve,
        }
    }

    pub const fn duration(self) -> Duration {
        self.duration
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MotionTarget {
    pub committed_value: MotionValue,
    pub timing: MotionTiming,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MotionInput {
    pub target: Option<MotionTarget>,
    pub preference: MotionPreference,
    pub visibility: MotionVisibility,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MotionWake {
    Transition,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MotionFrame {
    pub committed_value: MotionValue,
    pub displayed_value: MotionValue,
    pub wake_reason: Option<MotionWake>,
}

#[derive(Clone, Copy, Debug)]
struct Transition {
    from: MotionValue,
    started_at: Duration,
    timing: MotionTiming,
}

#[derive(Debug)]
pub struct Motion {
    committed_value: MotionValue,
    displayed_value: MotionValue,
    transition: Option<Transition>,
}

impl Motion {
    pub fn new(initial_value: MotionValue) -> Self {
        Self {
            committed_value: initial_value,
            displayed_value: initial_value,
            transition: None,
        }
    }

    /// Use one monotonic time origin for every update. Commit a new target on
    /// this update and keep requesting frames only while it is in transition.
    pub fn update(&mut self, now: Duration, input: MotionInput) -> MotionFrame {
        if input.preference == MotionPreference::Reduced
            || input.visibility == MotionVisibility::Suppressed
        {
            if let Some(target) = input.target {
                self.committed_value = target.committed_value;
            }
            self.settle();
            return self.frame();
        }

        self.sample(now);
        if let Some(target) = input.target {
            if target.committed_value != self.committed_value {
                self.committed_value = target.committed_value;
                if target.timing.duration.is_zero() || self.displayed_value == self.committed_value
                {
                    self.settle();
                } else {
                    self.transition = Some(Transition {
                        from: self.displayed_value,
                        started_at: now,
                        timing: target.timing,
                    });
                }
            }
        }
        self.frame()
    }

    fn sample(&mut self, now: Duration) {
        let Some(transition) = self.transition else {
            return;
        };
        let elapsed = now.saturating_sub(transition.started_at);
        if elapsed >= transition.timing.duration {
            self.settle();
        } else if elapsed.is_zero() {
            self.displayed_value = transition.from;
        } else {
            let elapsed_fraction = elapsed.as_secs_f64() / transition.timing.duration.as_secs_f64();
            let progress = transition.timing.curve.sample(elapsed_fraction);
            let from = transition.from.get();
            let to = self.committed_value.get();
            let value = from * (1.0 - progress) + to * progress;
            self.displayed_value = MotionValue(value.clamp(from.min(to), from.max(to)));
        }
    }

    fn settle(&mut self) {
        self.displayed_value = self.committed_value;
        self.transition = None;
    }

    fn frame(&self) -> MotionFrame {
        MotionFrame {
            committed_value: self.committed_value,
            displayed_value: self.displayed_value,
            wake_reason: self.transition.map(|_| MotionWake::Transition),
        }
    }
}
