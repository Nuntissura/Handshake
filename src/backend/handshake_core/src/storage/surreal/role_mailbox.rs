//! The role mailbox and the spec session log: tables that only the server reads and writes.

use surrealdb::types::{Object, Value};

use super::{SurrealStorage, SurrealStorageError};

impl SurrealStorage {
    /// Runs mailbox statements as the server and returns the checked response. No user has a right
    /// on these tables, so the scope of a signed-in request is not used.
    pub(crate) async fn role_mailbox_query(
        &self,
        statement: String,
        bindings: Object,
    ) -> Result<surrealdb::IndexedResults, SurrealStorageError> {
        let bindings = Value::Object(bindings);
        let leased = self.with_lease(move |client| {
            Box::pin(async move { Ok(client.query(statement).bind(bindings).await?.check()?) })
        });
        let timeout = self.effective_statement_timeout();
        match tokio::time::timeout(timeout, leased).await {
            Ok(result) => result,
            Err(_) => Err(SurrealStorageError::StatementTimeout {
                waited_ms: timeout.as_millis(),
            }),
        }
    }
}
