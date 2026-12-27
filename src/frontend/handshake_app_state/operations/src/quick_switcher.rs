//! Quick Switcher completion decisions. The host owns parsing, snapshots and wire receipts.

#[derive(Debug, Clone, Default)]
pub enum OpenEffect {
    #[default]
    Ready,
    AwaitMount { expected_open_count: u64 },
    Applied { detail: String },
}

#[derive(Debug, Clone, Default)]
pub struct Open {
    generation: u64,
    target: Option<String>,
    semantic: Option<String>,
    effect: OpenEffect,
}

impl Open {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn target(&self) -> Option<&str> {
        self.target.as_deref()
    }

    pub fn semantic(&self) -> Option<&str> {
        self.semantic.as_deref()
    }

    pub fn effect(&self) -> &OpenEffect {
        &self.effect
    }

    pub fn is_pending(&self) -> bool {
        matches!(self.effect, OpenEffect::AwaitMount { .. })
    }

    pub fn begin(
        &mut self,
        target: &str,
        expected_open_count: u64,
        semantic: impl FnOnce(&str) -> String,
    ) {
        if self.is_pending() {
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        self.target = Some(target.to_owned());
        self.semantic = Some(semantic(target));
        self.effect = OpenEffect::AwaitMount { expected_open_count };
    }

    pub fn update(
        &mut self,
        overlay_open: bool,
        open_count: u64,
        dialog_mounted: bool,
        search_mounted: bool,
        render: impl FnOnce(u64) -> String,
    ) -> &OpenEffect {
        if let OpenEffect::AwaitMount { expected_open_count } = &self.effect {
            if overlay_open
                && *expected_open_count == open_count
                && dialog_mounted
                && search_mounted
            {
                self.effect = OpenEffect::Applied {
                    detail: render(open_count),
                };
            }
        }
        &self.effect
    }
}

#[derive(Debug, Clone)]
pub struct Dispatch {
    pub query: String,
    pub expected_result_author_id: String,
    pub sequence: u64,
}

/// Transient instructions for projecting the receipt. Only Search owns the live dispatch.
#[derive(Debug)]
#[must_use]
pub enum SearchBeginEffect {
    Unchanged,
    AwaitDelivery,
    /// None means absent. Never echo the original payload.
    Malformed { payload_bytes: Option<usize> },
    NotDispatched {
        query: String,
        explicit_submission: Option<(String, u64)>,
        error: &'static str,
    },
}

#[derive(Debug)]
#[must_use]
pub enum SearchDeliveryEffect {
    Unchanged,
    Applied(Dispatch),
    Failed {
        dispatch: Dispatch,
        match_count: usize,
        error: String,
    },
}

#[derive(Debug, Clone, Default)]
pub struct Search {
    generation: u64,
    semantic: Option<String>,
    pending: Option<Dispatch>,
}

impl Search {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn semantic(&self) -> Option<&str> {
        self.semantic.as_deref()
    }

    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub fn begin(
        &mut self,
        payload: Option<&str>,
        semantic: String,
        explicit_submission: Option<(String, u64)>,
        parse: impl FnOnce(&str) -> Option<(String, String)>,
    ) -> SearchBeginEffect {
        if self.is_pending() {
            return SearchBeginEffect::Unchanged;
        }
        self.generation = self.generation.wrapping_add(1).max(1);
        self.semantic = Some(semantic);
        let Some((query, expected_result_author_id)) = payload.and_then(parse) else {
            return SearchBeginEffect::Malformed {
                payload_bytes: payload.map(str::len),
            };
        };
        match explicit_submission.as_ref() {
            Some((submitted, sequence)) if submitted == &query => {
                self.pending = Some(Dispatch {
                    query,
                    expected_result_author_id,
                    sequence: *sequence,
                });
                SearchBeginEffect::AwaitDelivery
            }
            _ => SearchBeginEffect::NotDispatched {
                query,
                explicit_submission,
                error: "valid quick-switcher search payload did not create a fresh explicit dispatch",
            },
        }
    }

    /// A stale delivery cannot consume this dispatch or trigger a row lookup.
    pub fn update(
        &mut self,
        overlay_open: bool,
        snapshot_query: &str,
        completed_sequence: Option<u64>,
        delivery_error: Option<&str>,
        count_matches: impl FnOnce(&str) -> usize,
    ) -> SearchDeliveryEffect {
        let Some(dispatch) = self
            .pending
            .take_if(|pending| completed_sequence == Some(pending.sequence))
        else {
            return SearchDeliveryEffect::Unchanged;
        };

        let match_count = count_matches(&dispatch.expected_result_author_id);
        let query = dispatch.query.as_str();
        if overlay_open && snapshot_query == query && delivery_error.is_none() && match_count == 1 {
            return SearchDeliveryEffect::Applied(dispatch);
        }
        let error = match delivery_error {
            Some(error) => format!("quick-switcher search delivery failed: {error}"),
            None if !overlay_open => {
                "quick-switcher closed before search delivery mounted".to_owned()
            }
            None if snapshot_query != query => {
                "quick-switcher query changed before search delivery mounted".to_owned()
            }
            None if match_count == 0 => {
                "expected quick-switcher result was absent from the captured AccessKit snapshot"
                    .to_owned()
            }
            None => {
                "expected quick-switcher result was not unique in the captured AccessKit snapshot"
                    .to_owned()
            }
        };
        SearchDeliveryEffect::Failed {
            dispatch,
            match_count,
            error,
        }
    }
}
