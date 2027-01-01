//! Command palette and atelier panel, an atelier item into a note, and a selection onto the Stage.

use std::collections::BTreeMap;
use std::time::Instant;

use crate::observed::{observed_operation, Channel, Observed, SameTarget, TargetMode};

/// The answer a routed selection waits for.
#[derive(Debug, Clone, Default)]
enum Route {
    #[default]
    None,
    Event {
        event_id: String,
        causal_action_id: String,
    },
    Refusal {
        request_id: String,
        causal_action_id: String,
    },
}

#[derive(Debug, Clone, Default)]
pub struct StageAction {
    observed: Observed,
    route: Route,
    menus: BTreeMap<String, SameTarget>,
}

observed_operation!(StageAction, Channel {
    effect: "mt033.ckc-stage-action",
    context: "wp-kernel-012-mt-033-v4",
    observer: "mt033.argus-action-completion",
    label: "MT-033 CastKit and Stage action completion",
});

impl StageAction {
    pub fn menu_token(&self, menu: &str) -> Option<String> {
        let state = self.menus.get(menu).copied().unwrap_or_default();
        state.token(&format!("mt033.open-{menu}"), Self::CHANNEL.context)
    }

    pub fn complete_menu_open(&mut self, menu: &str) {
        self.menus.entry(menu.to_owned()).or_default().complete();
    }

    pub fn declaration(&self, target: &str, semantic: &str, persistent: bool) -> Option<String> {
        if persistent {
            let semantic = self.observed.bound_semantic(target, semantic);
            self.observed.declare(&Self::CHANNEL, TargetMode::Persistent, semantic)
        } else {
            self.observed.declare(&Self::CHANNEL, TargetMode::Transient, semantic)
        }
    }

    pub fn begin(&mut self, now: Instant, target: &str, semantic: String) -> bool {
        self.begin_routed(now, target, semantic, Route::None)
    }

    fn begin_routed(&mut self, now: Instant, target: &str, semantic: String, route: Route) -> bool {
        let began = self.observed.begin(now, target.to_owned(), semantic);
        if began {
            self.route = route;
        }
        began
    }

    pub fn begin_route_success(
        &mut self,
        now: Instant,
        target: &str,
        semantic: String,
        event_id: String,
        causal_action_id: String,
    ) -> bool {
        self.begin_routed(now, target, semantic, Route::Event { event_id, causal_action_id })
    }

    pub fn begin_route_error(
        &mut self,
        now: Instant,
        target: &str,
        semantic: String,
        request_id: String,
        causal_action_id: String,
    ) -> bool {
        self.begin_routed(now, target, semantic, Route::Refusal { request_id, causal_action_id })
    }

    pub fn matches_route_success(&self, event: &str, action: &str) -> bool {
        self.is_pending()
            && matches!(&self.route, Route::Event { event_id, causal_action_id }
                if event_id == event && causal_action_id == action)
    }

    pub fn matches_route_error(&self, request: &str, action: &str) -> bool {
        self.is_pending()
            && matches!(&self.route, Route::Refusal { request_id, causal_action_id }
                if request_id == request && causal_action_id == action)
    }

    /// False when another control's action is the pending one.
    pub fn applied_for(&mut self, target: &str, detail: String) -> bool {
        self.target() == Some(target) && self.observed.applied(detail)
    }

    pub fn failed_for(&mut self, target: &str, error: String, detail: String) -> bool {
        self.target() == Some(target) && self.observed.failed(error, Some(detail))
    }
}
