//! The part every observed action shares: generation, bound target and meaning, outcome, and its wire form.

use std::time::{Duration, Instant};

use action_port::ClickCompletionState as State;
use semantic_snapshot::{UiTreeNode, UiTreeSnapshot};

/// An observer that stayed pending would make every later action end without a verdict, so waiting is bounded.
pub const OBSERVATION_WINDOW: Duration = Duration::from_secs(12);

/// The identity under which one operation publishes its observer.
#[derive(Debug, Clone, Copy)]
pub struct Channel {
    pub effect: &'static str,
    pub context: &'static str,
    pub observer: &'static str,
    pub label: &'static str,
}

/// What happens to the clicked control when the action succeeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetMode {
    /// Gone afterwards, such as a menu row.
    Transient,
    Persistent,
    /// Gone after success, still there after a refusal.
    Flexible,
}

impl Channel {
    pub fn declare(&self, mode: TargetMode, generation: u64, semantic: &str) -> Option<String> {
        let serialize = match mode {
            TargetMode::Transient => action_port::serialize_observer_click_target,
            TargetMode::Persistent => action_port::serialize_persistent_observer_click_target,
            TargetMode::Flexible => action_port::serialize_flexible_observer_click_target,
        };
        serialize(self.effect, self.context, generation, self.observer, semantic)
    }

    /// Add the observer to the tree a model reads. `node_id` is the host toolkit's id for the observer's author id.
    pub fn publish(&self, snapshot: &mut UiTreeSnapshot, node_id: u64, value: Option<String>) {
        if value.is_some() {
            push_status(snapshot, node_id, self.observer, self.label, value);
        }
    }
}

/// Add a status node without a place on the screen.
pub fn push_status(
    snapshot: &mut UiTreeSnapshot,
    node_id: u64,
    author_id: &str,
    label: &str,
    value: Option<String>,
) {
    snapshot.root.children.push(UiTreeNode {
        id: author_id.to_owned(),
        author_id: Some(author_id.to_owned()),
        node_id,
        role: "Status".to_owned(),
        label: Some(label.to_owned()),
        value,
        disabled: false,
        actions: Vec::new(),
        bounds: None,
        children: Vec::new(),
    });
    snapshot.widget_count = snapshot.widget_count.saturating_add(1);
}

fn with_node(node: &mut UiTreeNode, author_id: &str, change: &mut dyn FnMut(&mut UiTreeNode)) -> bool {
    if node.author_id.as_deref() == Some(author_id) {
        change(node);
        return true;
    }
    node.children.iter_mut().any(|child| with_node(child, author_id, change))
}

/// Put a declaration on the first control with this author id.
pub fn set_node_value(snapshot: &mut UiTreeSnapshot, author_id: &str, value: &str) -> bool {
    with_node(&mut snapshot.root, author_id, &mut |node| node.value = Some(value.to_owned()))
}

/// Withdraw the click of a control whose action is still running.
pub fn disable_node(snapshot: &mut UiTreeSnapshot, author_id: &str) {
    with_node(&mut snapshot.root, author_id, &mut |node| {
        node.disabled = true;
        node.actions.retain(|action| action != "Click");
    });
}

/// A token on the clicked control itself, for a control that stays: a menu that opens, a tab that activates.
#[derive(Debug, Clone, Copy, Default)]
pub struct SameTarget {
    generation: u64,
}

impl SameTarget {
    pub fn complete(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    pub fn token(&self, effect: &str, context: &str) -> Option<String> {
        let state = if self.generation == 0 { State::Ready } else { State::Applied };
        action_port::serialize_same_target_click_completion(effect, context, self.generation, state)
    }
}

#[derive(Debug, Clone, Default)]
enum Outcome {
    #[default]
    Ready,
    Pending {
        since: Instant,
    },
    Applied {
        detail: String,
    },
    Failed {
        error: String,
        detail: Option<String>,
    },
}

/// One action from dispatch to verdict. A verdict stays readable until the next action begins.
#[derive(Debug, Clone, Default)]
pub struct Observed {
    generation: u64,
    target: Option<String>,
    semantic: Option<String>,
    outcome: Outcome,
}

impl Observed {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn target(&self) -> Option<&str> {
        self.target.as_deref()
    }

    pub fn semantic(&self) -> Option<&str> {
        self.semantic.as_deref()
    }

    pub fn is_pending(&self) -> bool {
        matches!(self.outcome, Outcome::Pending { .. })
    }

    pub fn is_settled(&self) -> bool {
        matches!(self.outcome, Outcome::Applied { .. } | Outcome::Failed { .. })
    }

    /// False, and nothing changes, while another action is pending.
    pub fn begin(&mut self, now: Instant, target: String, semantic: String) -> bool {
        if self.is_pending() {
            return false;
        }
        self.generation = self.generation.wrapping_add(1).max(1);
        self.target = Some(target);
        self.semantic = Some(semantic);
        self.outcome = Outcome::Pending { since: now };
        true
    }

    pub fn applied(&mut self, detail: String) -> bool {
        self.settle(Outcome::Applied { detail })
    }

    pub fn failed(&mut self, error: String, detail: Option<String>) -> bool {
        self.settle(Outcome::Failed { error, detail })
    }

    fn settle(&mut self, outcome: Outcome) -> bool {
        let pending = self.is_pending();
        if pending {
            self.outcome = outcome;
        }
        pending
    }

    pub fn window_elapsed(&self, now: Instant) -> bool {
        matches!(self.outcome, Outcome::Pending { since }
            if now.saturating_duration_since(since) >= OBSERVATION_WINDOW)
    }

    /// Forget the action but keep the generation, so an older declaration can never match again.
    pub fn reset(&mut self) {
        *self = Self { generation: self.generation, ..Self::default() };
    }

    /// The meaning a control declares: the bound one for the control whose action is bound, else its own.
    pub fn bound_semantic<'a>(&'a self, target: &str, own: &'a str) -> &'a str {
        match self.semantic.as_deref() {
            Some(bound) if self.target.as_deref() == Some(target) => bound,
            _ => own,
        }
    }

    /// A control that disappears declares nothing while an action is pending.
    pub fn declare(&self, channel: &Channel, mode: TargetMode, semantic: &str) -> Option<String> {
        if mode == TargetMode::Transient && self.is_pending() {
            return None;
        }
        channel.declare(mode, self.generation, semantic)
    }

    pub fn observer_value(&self, channel: &Channel) -> Option<String> {
        let (effect, context, generation) = (channel.effect, channel.context, self.generation);
        let (target, semantic) = (self.target.as_deref(), self.semantic.as_deref());
        match &self.outcome {
            Outcome::Ready => {
                action_port::serialize_observer_click_state(effect, context, generation, State::Ready, None, None)
            }
            Outcome::Pending { .. } => action_port::serialize_observer_click_state(
                effect, context, generation, State::Pending, target, semantic,
            ),
            Outcome::Applied { detail } => action_port::serialize_observer_click_applied(
                effect, context, generation, target?, semantic?, detail,
            ),
            Outcome::Failed { error, detail } => action_port::serialize_observer_click_failure(
                effect, context, generation, target?, semantic?, error, detail.as_deref(),
            ),
        }
    }
}

/// The reading side and the plain verdicts, the same for every operation that holds an `observed` field.
macro_rules! observed_operation {
    ($operation:ident $(<$param:ident>)?, $channel:expr) => {
        impl $(<$param>)? $operation $(<$param>)? {
            pub const CHANNEL: $crate::observed::Channel = $channel;

            pub fn generation(&self) -> u64 {
                self.observed.generation()
            }

            pub fn is_pending(&self) -> bool {
                self.observed.is_pending()
            }

            pub fn target(&self) -> Option<&str> {
                self.observed.target()
            }

            pub fn semantic(&self) -> Option<&str> {
                self.observed.semantic()
            }

            pub fn observer_value(&self) -> Option<String> {
                self.observed.observer_value(&Self::CHANNEL)
            }

            pub fn complete_applied(&mut self, detail: String) {
                self.observed.applied(detail);
            }

            pub fn complete_failed(&mut self, error: String, detail: String) {
                self.observed.failed(error, Some(detail));
            }

            pub fn window_elapsed(&self, now: std::time::Instant) -> bool {
                self.observed.window_elapsed(now)
            }
        }
    };
}
pub(crate) use observed_operation;
