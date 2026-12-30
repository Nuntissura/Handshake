use super::{ResourceAuthorityError, SurrealStorage};

impl SurrealStorage {
    /// A restarted Core cannot prove the original Native process from a bearer or PID alone.
    /// Only the event committed with a process-bound lease identifies an enrolled session.
    pub(crate) async fn retire_previous_native_logins(&self) -> Result<(), ResourceAuthorityError> {
        let sessions = self.with_lease(|client| Box::pin(async move {
            let mut response = client.clone().query(r#"
                LET $enrolled = SELECT VALUE session_run_id FROM kernel_event_ledger
                    WHERE event_type = 'SESSION_RENEWED'
                      AND source_component = 'local_account_authority'
                      AND aggregate_type = 'local_account'
                      AND payload.schema_version = 'hsk.local_account_event@1'
                      AND payload.session_id = session_run_id;
                SELECT VALUE record::id(id) FROM authenticated_sessions
                    WHERE revoked_at = NONE AND authentication_strength = 'credential_exchange'
                      AND channel_binding_hash != NONE AND record::id(id) IN $enrolled;
            "#).await?.check()?;
            let rows: Vec<String> = response.take(1)?;
            Ok(rows)
        })).await?;
        for id in sessions {
            self.revoke_session(&id).await?;
        }
        Ok(())
    }
}
