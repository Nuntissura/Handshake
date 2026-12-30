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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn duration_is_absolute_and_checked_to_the_last_nanosecond() {
        let issued = DateTime::from_timestamp_nanos(1_000_000_000);
        let default = AccountSessionDuration::default();
        assert_eq!(json!(default), json!({"mode":"fixed", "minutes":720}));
        assert_eq!(
            default.deadline(issued),
            Ok(Some(issued + chrono::Duration::hours(12)))
        );
        assert_eq!(AccountSessionDuration::UntilClose {}.deadline(issued), Ok(None));
        let one = AccountSessionDuration::Fixed { minutes: 1 };
        let latest = DateTime::from_timestamp_nanos(i64::MAX);
        let start = latest - chrono::Duration::minutes(1);
        assert_eq!(one.deadline(start), Ok(Some(latest)));
        assert!(one.validate(start + chrono::Duration::nanoseconds(1)).is_err());
        assert!(AccountSessionDuration::Fixed { minutes: 0 }.validate(issued).is_err());
        assert!(AccountSessionDuration::Fixed { minutes: u32::MAX }
            .validate(issued)
            .is_err());
    }

    #[test]
    fn maximum_fixed_choice_survives_the_next_sign_in() {
        let now = Utc::now();
        let limit: AccountSessionDuration =
            serde_json::from_value(json!({"mode":"fixed", "minutes":525600})).unwrap();
        for issued in [now, now + chrono::Duration::minutes(1)] {
            assert_eq!(limit.deadline(issued), Ok(Some(issued + chrono::Duration::days(365))));
        }
        assert!(AccountSessionDuration::Fixed { minutes: 525_601 }
            .validate(now)
            .is_err());
    }

    #[test]
    fn account_duration_requires_exact_shape_and_is_not_an_editor_preference() {
        let entry = account_duration_entry();
        assert!(crate::preferences::lookup_editor_preference(entry.preference_id).is_none());
        for v in [
            json!({"mode":"fixed","minutes":1}),
            json!({"mode":"until_close"}),
        ] {
            entry.validate(&v).unwrap();
            let duration: AccountSessionDuration = serde_json::from_value(v.clone()).unwrap();
            assert_eq!(json!(duration), v);
        }
        for v in [
            json!({"mode":"fixed"}),
            json!({"mode":"fixed","minutes":0}),
            json!({"mode":"fixed","minutes":525601}),
            json!({"mode":"fixed","minutes":1.5}),
            json!({"mode":"fixed","minutes":-1}),
            json!({"mode":"fixed","minutes":"720"}),
            json!({"mode":"fixed","minutes":4294967296u64}),
            json!({"mode":"fixed","minutes":1,"account_id":"other"}),
            json!({"mode":"until_close","minutes":1}),
            json!({"mode":"forever"}),
            json!(null),
        ] {
            assert!(entry.validate(&v).is_err(), "{v}");
        }
    }
}
