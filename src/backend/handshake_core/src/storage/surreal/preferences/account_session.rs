//! Privileged account broker only. Read a snapshot, then recheck it in the
//! very transaction that issues or updates the authenticated session.
use super::*;
use crate::preferences::{
    account_duration_entry, AccountSessionDuration, PREF_ACCOUNT_SESSION_DURATION,
};
use crate::storage::surreal::{event_ledger, local_accounts::LocalSessionContext, SurrealClient};
use serde_json::json;
use surrealdb::types::Value as DbValue;

#[derive(SurrealValue)]
struct AccountRow {
    id: RecordId,
    owner_account_id: Option<RecordId>,
    preference_id: String,
    scope_kind: String,
    scope_ref: String,
    namespace: String,
    value_type: String,
    value: Value,
    default_value: Value,
    source: String,
    redaction_class: String,
    revision: i64,
    event_ledger_event_id: RecordId,
}

pub(crate) struct AccountSessionPreference {
    account: RecordId,
    record: RecordId,
    scope: PreferenceScope,
    pub(crate) revision: i64,
    pub(crate) duration: AccountSessionDuration,
    // Preserve the actual before-image for the transaction guard and receipt.
    stored_value: Option<Value>,
    event: Option<RecordId>,
}

#[derive(SurrealValue)]
struct Snapshot {
    account: RecordId,
    record: RecordId,
    preference_id: String,
    scope_ref: String,
    revision: Option<i64>,
    value: Option<Value>,
    event: Option<RecordId>,
}

fn invalid() -> SurrealStorageError {
    invalid_authority("invalid account session preference")
}

fn stored_duration(value: &Value) -> Result<AccountSessionDuration, SurrealStorageError> {
    // Older builds admitted fixed u32 durations above one year. Only that
    // exact shape can fall back to a shorter, safe default on sign-in.
    if value.as_object().is_some_and(|fields| fields.len() == 2)
        && value["mode"] == "fixed"
        && value["minutes"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .is_some_and(|minutes| minutes > AccountSessionDuration::MAX_MINUTES)
    {
        return Ok(AccountSessionDuration::default());
    }
    serde_json::from_value(value.clone()).map_err(|_| invalid())
}

impl AccountSessionPreference {
    fn unset(account_id: &str) -> Result<Self, SurrealStorageError> {
        let id = Uuid::parse_str(account_id).map_err(|_| invalid())?;
        if id.to_string() != account_id {
            return Err(invalid());
        }
        let scope = PreferenceScope {
            kind: PreferenceScopeKind::Surface,
            scope_ref: format!("settings.account.{id}"),
        };
        let key = preference_record_key(&scope, PREF_ACCOUNT_SESSION_DURATION);
        Ok(Self {
            account: RecordId::new("local_accounts", account_id.to_owned()),
            record: RecordId::new(PREFERENCE_RECORDS_TABLE, key),
            scope,
            revision: 0,
            duration: AccountSessionDuration::default(),
            stored_value: None,
            event: None,
        })
    }

    pub(crate) async fn load(
        client: &SurrealClient,
        account_id: &str,
    ) -> Result<Self, SurrealStorageError> {
        let mut pref = Self::unset(account_id)?;
        let row: Option<AccountRow> = client.select(pref.record.clone()).await?;
        if let Some(row) = row {
            let entry = account_duration_entry();
            if row.id != pref.record
                || row.owner_account_id.as_ref() != Some(&pref.account)
                || row.preference_id != entry.preference_id
                || row.scope_kind != pref.scope.kind.as_str()
                || row.scope_ref != pref.scope.scope_ref
                || row.namespace != entry.namespace
                || row.value_type != entry.value_type().as_str()
                || row.default_value != entry.default_value
                || row.redaction_class != entry.redaction_class.as_str()
                || row.source != PreferenceSource::Operator.as_str() || row.revision < 1
            {
                return Err(invalid());
            }
            pref.duration = stored_duration(&row.value)?;
            pref.stored_value = Some(row.value);
            pref.revision = row.revision;
            pref.event = Some(row.event_ledger_event_id);
        }
        Ok(pref)
    }

    pub(crate) fn guard(&self) -> DbValue {
        Snapshot {
            account: self.account.clone(),
            record: self.record.clone(),
            preference_id: PREF_ACCOUNT_SESSION_DURATION.into(),
            scope_ref: self.scope.scope_ref.clone(),
            revision: self.event.as_ref().map(|_| self.revision),
            value: self.stored_value.clone(),
            event: self.event.clone(),
        }
        .into_value()
    }

    pub(crate) fn change(
        &self,
        context: &LocalSessionContext,
        duration: AccountSessionDuration,
    ) -> Result<DbValue, SurrealStorageError> {
        let identity = &context.identity;
        if self.account != RecordId::new("local_accounts", identity.account_id.clone()) {
            return Err(invalid());
        }
        let entry = account_duration_entry();
        let value = json!(duration);
        entry.validate(&value).map_err(|_| invalid())?;
        let revision = self.revision.checked_add(1).ok_or_else(invalid)?;
        let receipt_id = Uuid::now_v7().to_string();
        let receipt = PreferenceChangeReceipt {
            schema_id: PREFERENCE_CHANGE_RECEIPT_SCHEMA_ID.into(),
            receipt_id: receipt_id.clone(),
            preference_id: entry.preference_id.into(),
            scope: self.scope.kind.as_str().into(),
            scope_ref: self.scope.scope_ref.clone(),
            before_revision: self.event.as_ref().map(|_| self.revision),
            after_revision: revision,
            old_value: self.stored_value.clone(),
            new_value: value.clone(),
            source: PreferenceSource::Operator.as_str().into(),
            actor: identity.principal_id.clone(),
            event_ledger_event_id: String::new(),
            created_at: Utc::now().to_rfc3339(),
        };
        let mut payload =
            preference_changed_event_payload(&receipt, entry.redaction_class, entry.value_type());
        payload["account_id"] = json!(identity.account_id);
        payload["principal_id"] = json!(identity.principal_id);
        payload["access_space_id"] = json!(identity.access_space_id);
        payload["session_id"] = json!(context.session_id);
        payload["delegation_chain"] = json!(context.delegation_chain);
        payload["policy_version"] = json!(context.policy_version);
        payload["resource_refs"] = json!([{"kind":"local_account","id":identity.account_id}]);
        payload["action"] = json!(entry.preference_id);
        payload["result"] = json!("allow");
        let aggregate = format!("surface:{}:{}", self.scope.scope_ref, entry.preference_id);
        let event = NewKernelEvent::builder(
            format!("PREFERENCE-{receipt_id}"),
            &context.session_id,
            KernelEventType::PreferenceRecordChanged,
            KernelActor::Operator(identity.principal_id.clone()),
        )
        .aggregate("preference_record", aggregate)
        .source_component("preferences")
        .payload(payload)
        .build()
        .map_err(|_| invalid())?;
        let (_, ledger) = event_ledger::prepare_event(event).map_err(|_| invalid())?;
        let event_id = ledger.record.clone();
        let DbValue::Object(mut content) = ledger.into_value() else {
            return Err(invalid());
        };
        content.remove("record");
        content.insert("owner_account_id", identity.account_id.clone());
        content.insert("actor_principal_id", identity.principal_id.clone());
        content.insert("authenticated_session_id", context.session_id.clone());
        content.insert("access_space_id", identity.access_space_id.clone());

        let DbValue::Object(mut bindings) = self.guard() else {
            return Err(invalid());
        };
        bindings.insert(
            "principal",
            RecordId::new("principals", identity.principal_id.clone()),
        );
        bindings.insert("new_event", event_id);
        bindings.insert("content", DbValue::Object(content));
        bindings.insert(
            "receipt",
            RecordId::new(PREFERENCE_CHANGE_RECEIPTS_TABLE, receipt_id),
        );
        bindings.insert("after_revision", revision);
        bindings.insert("new_value", value.clone().into_value());
        bindings.insert("namespace", entry.namespace.to_owned());
        bindings.insert("value_type", entry.value_type().as_str().to_owned());
        bindings.insert("default_value", entry.default_value.clone().into_value());
        bindings.insert("redaction", entry.redaction_class.as_str().to_owned());
        bindings.insert(
            "old_ref",
            receipt.old_value.map(|v| entry.receipt_value(v)).into_value(),
        );
        bindings.insert("new_ref", entry.receipt_value(value).into_value());
        Ok(DbValue::Object(bindings))
    }
}

// The session broker supplies $account and $principal from the authenticated
// session and binds $session_pref. Neither fragment commits independently.
pub(crate) const GUARD_SQL: &str = r#"
LET $duration_before = SELECT * FROM ONLY $session_pref.record;
IF $account != $session_pref.account
    OR ($duration_before = NONE AND $session_pref.revision != NONE)
    OR ($duration_before != NONE AND (
        $duration_before.owner_account_id != $account
        OR $duration_before.preference_id != $session_pref.preference_id
        OR $duration_before.scope_kind != 'surface'
        OR $duration_before.scope_ref != $session_pref.scope_ref
        OR $duration_before.revision != $session_pref.revision
        OR $duration_before.value != $session_pref.value
        OR $duration_before.event_ledger_event_id != $session_pref.event
    )) {
    THROW 'HSK-PREFERENCE-REVISION-CONFLICT';
};
"#;

pub(crate) const WRITE_SQL: &str = r#"
{
    IF $principal != $session_pref.principal OR $principal.account_id != $account {
        THROW 'HSK-403-PROTECTED-RESOURCE';
    };
    IF array::len((CREATE $session_pref.new_event CONTENT $session_pref.content RETURN VALUE id)) != 1 {
        THROW 'HSK-403-PROTECTED-RESOURCE';
    };
};
IF $duration_before = NONE {
    IF array::len((CREATE $session_pref.record SET
        owner_account_id = $account, preference_id = $session_pref.preference_id,
        scope_kind = 'surface', scope_ref = $session_pref.scope_ref,
        namespace = $session_pref.namespace, value_type = $session_pref.value_type,
        value = $session_pref.new_value, default_value = $session_pref.default_value,
        source = 'operator', redaction_class = $session_pref.redaction,
        revision = $session_pref.after_revision, updated_at = time::now(),
        updated_by = record::id($principal), event_ledger_event_id = $session_pref.new_event
        RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
} ELSE {
    IF array::len((UPDATE $session_pref.record SET
        value = $session_pref.new_value, revision = $session_pref.after_revision,
        updated_at = time::now(), updated_by = record::id($principal),
        event_ledger_event_id = $session_pref.new_event
        WHERE owner_account_id = $account AND revision = $session_pref.revision
        RETURN VALUE id)) != 1 { THROW 'HSK-PREFERENCE-REVISION-CONFLICT'; };
};
IF array::len((CREATE $session_pref.receipt SET
    owner_account_id = $account, preference_id = $session_pref.preference_id,
    scope_kind = 'surface', scope_ref = $session_pref.scope_ref,
    before_revision = $session_pref.revision, after_revision = $session_pref.after_revision,
    old_value = $session_pref.old_ref, new_value = $session_pref.new_ref,
    value_type = $session_pref.value_type, source = 'operator',
    actor = record::id($principal), redaction_class = $session_pref.redaction,
    event_ledger_event_id = $session_pref.new_event, created_at = time::now()
    RETURN VALUE id)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_well_formed_oversized_stored_choice_falls_back() {
        let oversized = json!({"mode":"fixed","minutes":525601});
        let effective = stored_duration(&oversized).unwrap();
        let issued = Utc::now();
        assert_eq!(
            effective.deadline(issued),
            Ok(Some(issued + chrono::Duration::hours(12)))
        );
        let short = json!({"mode":"fixed","minutes":1});
        assert_eq!(json!(stored_duration(&short).unwrap()), short);
        for invalid in [
            json!({"mode":"fixed","minutes":0}),
            json!({"mode":"fixed","minutes":525601,"unexpected":true}),
            json!({"mode":"until_close","minutes":525601}),
            json!({"mode":"fixed","minutes":4294967296u64}),
            json!({"mode":"fixed","minutes":"525601"}),
        ] {
            assert!(stored_duration(&invalid).is_err());
        }
    }

    #[test]
    fn account_keys_are_separate_and_the_generic_path_is_closed() {
        let a = AccountSessionPreference::unset("01234567-1234-5678-9876-123456789abc").unwrap();
        let b = AccountSessionPreference::unset("01234567-1234-5678-9876-123456789abd").unwrap();
        assert_ne!(a.record, b.record);
        assert_ne!(a.scope, b.scope);
        assert_eq!(a.revision, 0);
        assert_eq!(a.duration, AccountSessionDuration::default());
        assert!(AccountSessionPreference::unset("").is_err());
        assert!(reject_account_preference(PREF_ACCOUNT_SESSION_DURATION).is_err());
        assert!(reject_account_preference(crate::preferences::PREF_EDITOR_FONT_SIZE).is_ok());
    }
}
