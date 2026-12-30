//! Client state and wire checks only. These tests never request account authority.

use super::*;
use crate::local_account::mock_account_context;
use serde_json::json;

const ORIGIN: &str = "http://127.0.0.1:9911";

#[test]
fn duration_round_trips_and_checks_the_issuance_boundary() {
    let fixed = SignInLifetime::Minutes(DEFAULT_SIGN_IN_MINUTES);
    let close = SignInLifetime::UntilClose;
    for (choice, wire) in [
        (fixed, json!({"mode":"fixed", "minutes":720})),
        (close, json!({"mode":"until_close"})),
    ] {
        assert_eq!(serde_json::to_value(choice).unwrap(), wire);
        assert_eq!(serde_json::from_value::<SignInLifetime>(wire).unwrap(), choice);
    }
    let ceiling = DateTime::from_timestamp_nanos(i64::MAX);
    let issued = ceiling - chrono::Duration::minutes(720);
    assert_eq!(fixed.limit(issued), Some(ceiling));
    assert_eq!(close.limit(issued), Some(ceiling));
    assert_eq!(fixed.limit(issued + chrono::Duration::nanoseconds(1)), None);
    assert_eq!(SignInLifetime::Minutes(0).limit(issued), None);
    assert_eq!(SignInLifetime::Minutes(u32::MAX).limit(issued), None);
}

#[test]
fn fixed_limit_stays_valid_at_a_later_login() {
    let first = Utc::now();
    for issued in [first, first + chrono::Duration::days(366)] {
        let context = mock_account_context(ORIGIN);
        let lifetime = SignInLifetime::Minutes(525_600);
        let expires_at = issued + chrono::Duration::days(365);
        assert_eq!(lifetime.limit(issued), Some(expires_at));
        assert_eq!(SignInLifetime::Minutes(525_601).limit(issued), None);
        let timing = Timing { lifetime: Some(lifetime), issued_at: Some(issued), expires_at };
        assert!(timing.valid());
        context.clock.set(timing);
        let account = AccountUi { context: Some(context), ..AccountUi::default() };
        assert_eq!(account.sign_in_settings().max_minutes, 525_600);
    }
}

#[test]
fn exchange_keeps_the_earlier_server_cap_and_expiry_locks_all_copies() {
    let source = mock_account_context(ORIGIN);
    let now = Utc::now();
    let mut wire = json!({
        "schema_version": "hsk.authenticated_session@1",
        "session_id": source.session_id, "account_id": source.account_id,
        "principal_id": source.principal_id, "access_space_id": source.access_space_id,
        "session_token": source.session_token,
        "lifetime": SignInLifetime::UntilClose,
        "issued_at": now - chrono::Duration::hours(1),
        "expires_at": now + chrono::Duration::hours(1)
    });
    let context = exchange(wire.clone(), ORIGIN, source.channel_token.clone()).unwrap();
    let copy = context.clone();
    let mut account = AccountUi { context: Some(Arc::new(context)), ..AccountUi::default() };
    assert_eq!(account.sign_in_settings().lifetime, Some(SignInLifetime::UntilClose));
    let live = copy.clock.timing().unwrap();
    assert_eq!(live.expires_at, now + chrono::Duration::hours(1));
    copy.clock.set(Timing { expires_at: now, ..live });
    assert_eq!(account.sign_in_settings().status, SignInStatus::Expired);
    account.lock_ended_session();
    assert!(account.context.is_none());
    copy.clock.set(live);
    assert!(!copy.is_active(), "a late reply cannot restore an ended login");
    wire["expires_at"] = json!(now);
    assert!(exchange(wire, ORIGIN, source.channel_token.clone()).is_err());
}

#[test]
fn response_must_match_the_login_and_an_elapsed_choice_locks_immediately() {
    let owner = mock_account_context(ORIGIN);
    let issued = Utc::now() - chrono::Duration::hours(1);
    let original = Timing {
        lifetime: Some(SignInLifetime::UntilClose),
        issued_at: Some(issued),
        expires_at: issued + chrono::Duration::hours(12),
    };
    owner.clock.set(original);
    let choice = SignInLifetime::Minutes(30);
    let mut ack: Confirmation = serde_json::from_value(json!({
        "schema_version": "hsk.session_lifetime@1",
        "account_id": owner.account_id, "principal_id": owner.principal_id,
        "access_space_id": owner.access_space_id, "session_id": owner.session_id,
        "lifetime": choice, "issued_at": issued,
        "expires_at": issued + chrono::Duration::minutes(30), "ended": true
    })).unwrap();
    assert!(ack.matches(&owner, choice));
    assert!(!ack.matches(&owner, SignInLifetime::UntilClose));
    ack.session_id.clear();
    assert!(!ack.matches(&owner, choice));
    ack.session_id.clone_from(&owner.session_id);
    let mut account = AccountUi { context: Some(owner.clone()), ..AccountUi::default() };
    account.finish_lifetime_update(Update {
        owner: mock_account_context(ORIGIN),
        result: Err(ChangeError::Refused),
    });
    assert_eq!(account.sign_in_settings().status, SignInStatus::Ready);
    account.finish_lifetime_update(Update { owner: owner.clone(), result: Err(ChangeError::Refused) });
    assert_eq!(account.sign_in_settings().status, SignInStatus::Failed);
    assert_eq!(account.sign_in_settings().lifetime, original.lifetime);
    assert_eq!(owner.clock.timing().unwrap().expires_at, original.expires_at);
    account.finish_lifetime_update(Update {
        owner: owner.clone(),
        result: Err(ChangeError::Unconfirmed(SignInLifetime::Minutes(120))),
    });
    assert_eq!(owner.clock.timing().unwrap().expires_at, issued + chrono::Duration::hours(2));
    assert_eq!(account.sign_in_settings().lifetime, original.lifetime);
    account.finish_lifetime_update(Update { owner: owner.clone(), result: Ok(ack) });
    assert!(account.context.is_none() && !owner.is_active());
    assert!(account.error.as_deref().unwrap().contains("saved"));
    assert!(!account.take_reset_requested(), "keep private edits locked");
}

#[test]
fn exhausted_shutdown_budget_ends_only_the_login_owned_by_this_window() {
    let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
    let context = mock_account_context(ORIGIN);
    let mut account = AccountUi { context: Some(context.clone()), ..AccountUi::default() };
    account.end_owned_session(ORIGIN, &runtime, Instant::now());
    assert!(context.is_active());
    account.session = SessionUi::owned(&context);
    account.end_owned_session(ORIGIN, &runtime, Instant::now());
    assert!(!context.is_active());
}
