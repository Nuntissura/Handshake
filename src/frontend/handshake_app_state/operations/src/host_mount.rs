/// BOUNDED observation window for one host-mount action, mirroring MT-028/MT-064's rationale: an
/// observer that stays `Pending` forever would silently strand every later action as `Indeterminate`,
/// which is a worse failure than an honest typed rejection.
const MT079_HOST_MOUNT_OBSERVATION_WINDOW: std::time::Duration = std::time::Duration::from_secs(12);

/// The exact authoritative post-state one bound MT-079 host-mount action is waiting for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mt079HostMountExpectation {
    /// A VIEW > Open Editor Surfaces leaf opened one surface on the module target pane.
    OpenSurface {
        target_pane_id: String,
        pane_type_label: String,
        /// The target pane's tab count BEFORE dispatch.
        prior_pane_tabs: usize,
        /// The total tab count across EVERY pane before dispatch (the duplicate-pane guard).
        prior_total_tabs: usize,
        /// `true` when the target pane already hosted this surface, so the open must REUSE it and the
        /// counts must not move at all.
        expect_reuse: bool,
    },
    /// A tab close button removed one exact mounted tab.
    CloseTab {
        pane_id: String,
        closed_pane_type_label: String,
        closed_content_id: Option<String>,
        prior_pane_tabs: usize,
        prior_total_tabs: usize,
        /// Sibling pane tab counts before dispatch; a close must not disturb any of them.
        prior_sibling_tabs: Vec<(String, usize)>,
    },
    /// A pane-header / tab "Pop Out" detached one exact pane into its own window.
    PopOut { pane_id: String },
}

/// The live host-mount facts the reconciler compares an expectation against. Sampled from the
/// authoritative tab/pane model each snapshot pass, never from the AccessKit projection.
#[derive(Debug, Clone, Default)]
pub struct Mt079HostMountObservation {
    pub pane_tabs: Vec<(String, usize)>,
    pub total_tabs: usize,
    pub active_pane_id: Option<String>,
    pub active_tab_pane_type_label: Option<String>,
    pub active_tab_content_id: Option<String>,
    pub target_pane_hosts_type: bool,
    pub target_pane_type_instances: usize,
    pub closed_identity_absent: bool,
    pub popped_out: bool,
    pub pane_record_present: bool,
}

impl Mt079HostMountObservation {
    fn pane_tabs_for(&self, pane_id: &str) -> Option<usize> {
        self.pane_tabs
            .iter()
            .find(|(id, _)| id == pane_id)
            .map(|(_, count)| *count)
    }
}

/// The current projection and its wake reason. Only a pending operation
/// needs another authoritative observation from a host snapshot.
#[derive(Debug, Clone, Default)]
pub enum Effect {
    #[default]
    Ready,
    AwaitObservation { since: std::time::Instant },
    Applied { detail: String },
    Failed { error: String, detail: String },
}

/// One durable MT-079 host-mount observer. Mirrors the proven MT-024 / MT-028 / MT-064 observer
/// shape: a monotonic generation, the exact pending target, the pre-dispatch semantic that binds the
/// receipt causally, a bounded observation window, and a terminal detail carrying the authoritative
/// post-state an external verifier can recompute.
#[derive(Debug, Clone, Default)]
pub struct Completion {
    generation: u64,
    effect: Effect,
    pending_target: Option<String>,
    semantic_value: Option<String>,
    expectation: Option<Mt079HostMountExpectation>,
}

impl Completion {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn effect(&self) -> &Effect {
        &self.effect
    }

    pub fn target(&self) -> Option<&str> {
        self.pending_target.as_deref()
    }

    pub fn semantic(&self) -> Option<&str> {
        self.semantic_value.as_deref()
    }

    pub fn expectation(&self) -> Option<&Mt079HostMountExpectation> {
        self.expectation.as_ref()
    }

    pub fn is_pending(&self) -> bool {
        matches!(self.effect, Effect::AwaitObservation { .. })
    }

    pub fn begin(
        &mut self,
        now: impl FnOnce() -> std::time::Instant,
        target: String,
        semantic_value: String,
        expectation: Mt079HostMountExpectation,
    ) -> bool {
        if self.is_pending() {
            return false;
        }
        self.generation = self.generation.wrapping_add(1).max(1);
        self.pending_target = Some(target);
        self.semantic_value = Some(semantic_value);
        self.expectation = Some(expectation);
        self.effect = Effect::AwaitObservation { since: now() };
        true
    }

    /// Terminalize against the AUTHORITATIVE live tab/pane observation. A mismatch that is still
    /// inside the bounded window stays `Pending` (the effect may not have landed yet); a DUPLICATE or
    /// a sibling-disturbing outcome is a typed FAILURE immediately, because those can never become
    /// correct by waiting.
    pub fn update(
        &mut self,
        now: impl FnOnce() -> std::time::Instant,
        observed: &Mt079HostMountObservation,
        render: impl FnOnce(&Mt079HostMountExpectation, Option<usize>, Option<bool>) -> String,
    ) -> &Effect {
        let Effect::AwaitObservation { since } = &self.effect else {
            return &self.effect;
        };
        let Some(expectation) = self.expectation.as_ref() else {
            return &self.effect;
        };
        let since = *since;
        let elapsed = || {
            now().saturating_duration_since(since) >= MT079_HOST_MOUNT_OBSERVATION_WINDOW
        };
        match expectation {
            Mt079HostMountExpectation::OpenSurface {
                target_pane_id,
                pane_type_label,
                prior_pane_tabs,
                prior_total_tabs,
                expect_reuse,
            } => {
                let expected_delta = usize::from(!*expect_reuse);
                let pane_tabs = observed.pane_tabs_for(target_pane_id);
                let detail = render(expectation, pane_tabs, None);
                // A duplicate instance of the intended surface on the target pane, or more than the
                // intended delta anywhere, can never become correct: fail it typed straight away.
                if observed.target_pane_type_instances > 1
                    || observed.total_tabs > prior_total_tabs.saturating_add(expected_delta)
                {
                    self.effect = Effect::Failed {
                        error: format!(
                            "MT-079 open of {pane_type_label} on {target_pane_id} produced a duplicate pane instance"
                        ),
                        detail,
                    };
                    return &self.effect;
                }
                let landed = observed.active_pane_id.as_deref() == Some(target_pane_id.as_str())
                    && observed.active_tab_pane_type_label.as_deref()
                        == Some(pane_type_label.as_str())
                    && observed.active_tab_content_id.is_none()
                    && pane_tabs == Some(prior_pane_tabs.saturating_add(expected_delta))
                    && observed.total_tabs == prior_total_tabs.saturating_add(expected_delta)
                    && observed.target_pane_type_instances == 1;
                if landed {
                    self.effect = Effect::Applied { detail };
                } else if elapsed() {
                    self.effect = Effect::Failed {
                        error: format!(
                            "MT-079 open of {pane_type_label} did not reach the target pane within the bounded {}s window",
                            MT079_HOST_MOUNT_OBSERVATION_WINDOW.as_secs()
                        ),
                        detail,
                    };
                }
            }
            Mt079HostMountExpectation::CloseTab {
                pane_id,
                closed_pane_type_label,
                closed_content_id: _,
                prior_pane_tabs,
                prior_total_tabs,
                prior_sibling_tabs,
            } => {
                let pane_tabs = observed.pane_tabs_for(pane_id);
                let siblings_intact = prior_sibling_tabs
                    .iter()
                    .all(|(sibling, count)| observed.pane_tabs_for(sibling) == Some(*count));
                let detail = render(expectation, pane_tabs, Some(siblings_intact));
                if !siblings_intact {
                    self.effect = Effect::Failed {
                        error: format!("MT-079 close on {pane_id} disturbed a sibling pane's tabs"),
                        detail,
                    };
                    return &self.effect;
                }
                let closed = observed.closed_identity_absent
                    && pane_tabs == Some(prior_pane_tabs.saturating_sub(1))
                    && observed.total_tabs == prior_total_tabs.saturating_sub(1);
                if closed {
                    self.effect = Effect::Applied { detail };
                } else if elapsed() {
                    self.effect = Effect::Failed {
                        error: format!(
                            "MT-079 close of {closed_pane_type_label} on {pane_id} did not remove the exact tab within the bounded {}s window",
                            MT079_HOST_MOUNT_OBSERVATION_WINDOW.as_secs()
                        ),
                        detail,
                    };
                }
            }
            Mt079HostMountExpectation::PopOut { pane_id } => {
                let detail = render(expectation, None, None);
                if observed.popped_out && observed.pane_record_present {
                    self.effect = Effect::Applied { detail };
                } else if elapsed() {
                    self.effect = Effect::Failed {
                        error: format!(
                            "MT-079 pop-out of {pane_id} did not reach the detached host within the bounded {}s window",
                            MT079_HOST_MOUNT_OBSERVATION_WINDOW.as_secs()
                        ),
                        detail,
                    };
                }
            }
        }
        &self.effect
    }
}
