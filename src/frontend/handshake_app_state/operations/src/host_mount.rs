//! Opening a surface in a pane, closing a tab, and detaching a pane into its own window.

use std::time::Instant;

use crate::observed::{observed_operation, Channel, Observed, TargetMode, OBSERVATION_WINDOW};

pub const PANE_POP_OUT_TARGET: &str = "ctx-menu.pane.pop_out";
pub const TAB_POP_OUT_TARGET: &str = "ctx-menu.tab.pop_out";

/// The tabs and panes the action must leave behind, with the counts from before it ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expectation {
    OpenSurface {
        target_pane_id: String,
        pane_type_label: String,
        prior_pane_tabs: usize,
        /// Across every pane, so a second copy in another pane is noticed.
        prior_total_tabs: usize,
        /// The pane already showed this surface: it is used again and no count moves.
        expect_reuse: bool,
    },
    CloseTab {
        pane_id: String,
        closed_pane_type_label: String,
        closed_content_id: Option<String>,
        prior_pane_tabs: usize,
        prior_total_tabs: usize,
        /// A close may not touch any other pane.
        prior_sibling_tabs: Vec<(String, usize)>,
    },
    PopOut {
        pane_id: String,
    },
}

/// The tabs and panes as the shell holds them now, not as the accessibility tree shows them.
#[derive(Debug, Clone, Default)]
pub struct Observation {
    pub pane_tabs: Vec<(String, usize)>,
    pub total_tabs: usize,
    pub active_pane_id: Option<String>,
    pub active_tab_pane_type_label: Option<String>,
    pub active_tab_content_id: Option<String>,
    pub target_pane_type_instances: usize,
    pub closed_identity_absent: bool,
    pub popped_out: bool,
    pub pane_record_present: bool,
}

impl Observation {
    fn pane_tabs_for(&self, pane_id: &str) -> Option<usize> {
        self.pane_tabs.iter().find(|(id, _)| id == pane_id).map(|(_, count)| *count)
    }
}

#[derive(Debug, Clone, Default)]
pub struct HostMount {
    observed: Observed,
    expectation: Option<Expectation>,
}

observed_operation!(HostMount, Channel {
    effect: "mt079.host-mount",
    context: "wp-kernel-012-mt-079-v5",
    observer: "mt079.host-mount-completion",
    label: "MT-079 host-mount action completion",
});

impl HostMount {
    pub fn expectation(&self) -> Option<&Expectation> {
        self.expectation.as_ref()
    }

    pub fn declaration(&self, semantic: &str) -> Option<String> {
        self.observed.declare(&Self::CHANNEL, TargetMode::Transient, semantic)
    }

    pub fn begin(&mut self, now: Instant, target: String, semantic: String, expectation: Expectation) -> bool {
        let began = self.observed.begin(now, target, semantic);
        if began {
            self.expectation = Some(expectation);
        }
        began
    }

    /// A second copy or a disturbed neighbour never becomes right by waiting, so that fails at once. Anything else
    /// may still be on its way until the window ends.
    pub fn update(&mut self, now: Instant, observed: &Observation) {
        let Some(expectation) = self.expectation.as_ref().filter(|_| self.observed.is_pending()) else {
            return;
        };
        let (landed, broken, missed, detail) = match expectation {
            Expectation::OpenSurface {
                target_pane_id,
                pane_type_label,
                prior_pane_tabs,
                prior_total_tabs,
                expect_reuse,
            } => {
                let added = usize::from(!*expect_reuse);
                let pane_tabs = observed.pane_tabs_for(target_pane_id);
                let duplicate = observed.target_pane_type_instances > 1
                    || observed.total_tabs > prior_total_tabs.saturating_add(added);
                let landed = observed.active_pane_id.as_deref() == Some(target_pane_id.as_str())
                    && observed.active_tab_pane_type_label.as_deref() == Some(pane_type_label.as_str())
                    && observed.active_tab_content_id.is_none()
                    && pane_tabs == Some(prior_pane_tabs.saturating_add(added))
                    && observed.total_tabs == prior_total_tabs.saturating_add(added)
                    && observed.target_pane_type_instances == 1;
                let detail = serde_json::json!({
                    "schema_id": "hsk.wp_kernel_012.mt_079.open_surface_post_state@1",
                    "target_pane_id": target_pane_id,
                    "pane_type_label": pane_type_label,
                    "expected_reuse": expect_reuse,
                    "prior_pane_tabs": prior_pane_tabs,
                    "observed_pane_tabs": pane_tabs,
                    "prior_total_tabs": prior_total_tabs,
                    "observed_total_tabs": observed.total_tabs,
                    "active_pane_id": observed.active_pane_id,
                    "active_tab_pane_type": observed.active_tab_pane_type_label,
                    "active_tab_content_id": observed.active_tab_content_id,
                    "target_pane_type_instances": observed.target_pane_type_instances,
                });
                (
                    landed,
                    duplicate.then(|| {
                        format!("MT-079 open of {pane_type_label} on {target_pane_id} produced a duplicate pane instance")
                    }),
                    format!("MT-079 open of {pane_type_label} did not reach the target pane"),
                    detail,
                )
            }
            Expectation::CloseTab {
                pane_id,
                closed_pane_type_label,
                closed_content_id,
                prior_pane_tabs,
                prior_total_tabs,
                prior_sibling_tabs,
            } => {
                let pane_tabs = observed.pane_tabs_for(pane_id);
                let siblings_intact = prior_sibling_tabs
                    .iter()
                    .all(|(sibling, count)| observed.pane_tabs_for(sibling) == Some(*count));
                let closed = observed.closed_identity_absent
                    && pane_tabs == Some(prior_pane_tabs.saturating_sub(1))
                    && observed.total_tabs == prior_total_tabs.saturating_sub(1);
                let detail = serde_json::json!({
                    "schema_id": "hsk.wp_kernel_012.mt_079.close_tab_post_state@1",
                    "pane_id": pane_id,
                    "closed_pane_type_label": closed_pane_type_label,
                    "closed_content_id": closed_content_id,
                    "closed_identity_absent": observed.closed_identity_absent,
                    "prior_pane_tabs": prior_pane_tabs,
                    "observed_pane_tabs": pane_tabs,
                    "prior_total_tabs": prior_total_tabs,
                    "observed_total_tabs": observed.total_tabs,
                    "prior_sibling_tabs": prior_sibling_tabs,
                    "observed_sibling_tabs": observed.pane_tabs,
                    "siblings_intact": siblings_intact,
                });
                (
                    closed,
                    (!siblings_intact).then(|| format!("MT-079 close on {pane_id} disturbed a sibling pane's tabs")),
                    format!("MT-079 close of {closed_pane_type_label} on {pane_id} did not remove the exact tab"),
                    detail,
                )
            }
            Expectation::PopOut { pane_id } => {
                let detail = serde_json::json!({
                    "schema_id": "hsk.wp_kernel_012.mt_079.popout_post_state@1",
                    "pane_id": pane_id,
                    "popped_out": observed.popped_out,
                    "pane_record_present": observed.pane_record_present,
                });
                (
                    observed.popped_out && observed.pane_record_present,
                    None,
                    format!("MT-079 pop-out of {pane_id} did not reach the detached host"),
                    detail,
                )
            }
        };
        if let Some(error) = broken {
            self.observed.failed(error, Some(detail.to_string()));
        } else if landed {
            self.observed.applied(detail.to_string());
        } else if self.observed.window_elapsed(now) {
            let error = format!("{missed} within the bounded {}s window", OBSERVATION_WINDOW.as_secs());
            self.observed.failed(error, Some(detail.to_string()));
        }
    }
}
