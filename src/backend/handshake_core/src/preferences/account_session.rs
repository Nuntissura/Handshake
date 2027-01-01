use super::{PreferenceConstraint, PreferenceSchemaEntry, PreferenceScopeKind, RedactionClass};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};

pub(crate) const PREF_ACCOUNT_SESSION_DURATION: &str = "account.session-duration";

/// A local sign-in preference. A server lease may expire or be revoked sooner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum AccountSessionDuration {
    Fixed {
        #[serde(deserialize_with = "fixed_minutes")]
        minutes: u32,
    },
    UntilClose {},
}

fn fixed_minutes<'de, D: Deserializer<'de>>(input: D) -> Result<u32, D::Error> {
    let minutes = u32::deserialize(input)?;
    AccountSessionDuration::check_minutes(minutes).map_err(serde::de::Error::custom)?;
    Ok(minutes)
}

impl Default for AccountSessionDuration {
    fn default() -> Self {
        Self::Fixed { minutes: 720 }
    }
}

impl AccountSessionDuration {
    pub(crate) const MAX_MINUTES: u32 = 365 * 24 * 60;

    fn check_minutes(minutes: u32) -> Result<(), &'static str> {
        if !(1..=Self::MAX_MINUTES).contains(&minutes) {
            return Err("sign-in duration must be between 1 and 525600 minutes");
        }
        Ok(())
    }

    pub(crate) fn deadline(
        self,
        issued_at: DateTime<Utc>,
    ) -> Result<Option<DateTime<Utc>>, &'static str> {
        match self {
            Self::UntilClose {} => Ok(None),
            Self::Fixed { minutes } => {
                Self::check_minutes(minutes)?;
                issued_at
                    .checked_add_signed(chrono::Duration::minutes(i64::from(minutes)))
                    .filter(|deadline| deadline.timestamp_nanos_opt().is_some())
                    .map(Some)
                    .ok_or("session deadline is outside the timestamp range")
            }
        }
    }

    pub(crate) fn validate(self, issued_at: DateTime<Utc>) -> Result<(), &'static str> {
        self.deadline(issued_at).map(|_| ())
    }
}

// Resolved only by the authenticated account broker, never by editor preference lookup.
pub(crate) fn account_duration_entry() -> PreferenceSchemaEntry {
    PreferenceSchemaEntry {
        preference_id: PREF_ACCOUNT_SESSION_DURATION,
        namespace: "account",
        scope_kind: PreferenceScopeKind::Surface,
        label: "Stay signed in",
        constraint: PreferenceConstraint::AccountSessionDuration,
        redaction_class: RedactionClass::NonPublic,
        default_value: serde_json::json!(AccountSessionDuration::default()),
    }
}
