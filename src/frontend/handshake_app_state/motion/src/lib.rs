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

#[cfg(test)]
mod tests {
    use super::*;

    fn value(value: f64) -> MotionValue {
        MotionValue::new(value).unwrap()
    }

    fn target(value_to_commit: f64, timing: MotionTiming) -> MotionTarget {
        MotionTarget {
            committed_value: value(value_to_commit),
            timing,
        }
    }

    fn visible(target: Option<MotionTarget>) -> MotionInput {
        MotionInput {
            target,
            preference: MotionPreference::Normal,
            visibility: MotionVisibility::Visible,
        }
    }

    #[test]
    fn starts_at_the_displayed_value_and_wakes_only_until_settled() {
        let mut motion = Motion::new(value(0.0));
        let start = Duration::from_secs(1 << 60);
        let idle = motion.update(start, visible(None));
        assert_eq!(idle.wake_reason, None);
        let initial = motion.update(start, visible(Some(target(10.0, MotionTiming::SETTLE))));
        assert_eq!(initial.committed_value, value(10.0));
        assert_eq!(initial.displayed_value, value(0.0));
        assert_eq!(initial.wake_reason, Some(MotionWake::Transition));

        let middle = motion.update(start + Duration::from_millis(75), visible(None));
        assert!((5.0..10.0).contains(&middle.displayed_value.get()));
        let end = motion.update(start + Duration::from_millis(150), visible(None));
        assert_eq!(end.displayed_value, value(10.0));
        assert_eq!(end.wake_reason, None);
        let snap = motion.update(
            start + Duration::from_millis(151),
            visible(Some(target(20.0, MotionTiming::TAB_DOCK_PRESET_SWITCH))),
        );
        assert_eq!(snap.displayed_value, value(20.0));
        assert_eq!(snap.wake_reason, None);
        assert!(MotionValue::new(f64::NAN).is_none());
    }

    #[test]
    fn interruption_samples_the_current_curve_before_retargeting() {
        let mut motion = Motion::new(value(0.0));
        let mut reference = Motion::new(value(0.0));
        let input = visible(Some(target(10.0, MotionTiming::SETTLE)));
        motion.update(Duration::ZERO, input);
        reference.update(Duration::ZERO, input);
        let interrupt_time = Duration::from_millis(50);
        let expected = reference.update(interrupt_time, visible(None));
        let interrupted = motion.update(
            interrupt_time,
            visible(Some(target(20.0, MotionTiming::OVERLAY_IN))),
        );
        assert_eq!(interrupted.displayed_value, expected.displayed_value);
        assert_eq!(interrupted.committed_value, value(20.0));
        assert_eq!(interrupted.wake_reason, Some(MotionWake::Transition));
        let settled = motion.update(Duration::from_millis(150), visible(None));
        assert_eq!(settled.displayed_value, value(20.0));
        assert_eq!(settled.wake_reason, None);
    }

    #[test]
    fn reversing_preserves_the_current_sample_and_does_not_overshoot() {
        let mut motion = Motion::new(value(0.0));
        motion.update(
            Duration::ZERO,
            visible(Some(target(10.0, MotionTiming::SETTLE))),
        );
        let reversal_time = Duration::from_millis(60);
        let original = motion.update(reversal_time, visible(None));
        let reversal = motion.update(
            reversal_time,
            visible(Some(target(0.0, MotionTiming::HANDPICK_COMPOSER_REVEAL))),
        );
        assert_eq!(reversal.displayed_value, original.displayed_value);
        let middle = motion.update(Duration::from_millis(160), visible(None));
        assert!((0.0..original.displayed_value.get()).contains(&middle.displayed_value.get()));
        let end = motion.update(Duration::from_millis(260), visible(None));
        assert_eq!(end.displayed_value, value(0.0));
        assert_eq!(end.wake_reason, None);
    }

    #[test]
    fn reduced_and_suppressed_motion_settle_without_future_wakes() {
        let mut motion = Motion::new(value(0.0));
        let initial = visible(Some(target(10.0, MotionTiming::SETTLE)));
        motion.update(Duration::ZERO, initial);
        let reduced = motion.update(
            Duration::from_millis(10),
            MotionInput {
                preference: MotionPreference::Reduced,
                ..initial
            },
        );
        assert_eq!(reduced.displayed_value, value(10.0));
        assert_eq!(reduced.wake_reason, None);
        motion.update(
            Duration::from_millis(20),
            visible(Some(target(20.0, MotionTiming::SETTLE))),
        );
        let hidden = motion.update(
            Duration::from_millis(30),
            MotionInput {
                visibility: MotionVisibility::Suppressed,
                ..visible(None)
            },
        );
        assert_eq!(hidden.displayed_value, value(20.0));
        assert_eq!(hidden.wake_reason, None);
        assert_eq!(
            motion.update(Duration::from_millis(31), visible(None)),
            hidden
        );
    }

    #[test]
    fn duplicate_commits_do_not_restart_an_active_transition() {
        let mut motion = Motion::new(value(0.0));
        let mut reference = Motion::new(value(0.0));
        let initial = visible(Some(target(10.0, MotionTiming::SETTLE)));
        motion.update(Duration::ZERO, initial);
        reference.update(Duration::ZERO, initial);
        let duplicate = visible(Some(target(10.0, MotionTiming::MENU_OPEN_CLOSE)));
        let sample_time = Duration::from_millis(75);
        assert_eq!(
            motion.update(sample_time, duplicate),
            reference.update(sample_time, visible(None))
        );
        let settled = motion.update(Duration::from_millis(150), duplicate);
        assert_eq!(settled.displayed_value, value(10.0));
        assert_eq!(settled.wake_reason, None);
    }
}
