//! The limits. They never remove the newest version of a file, so that every file in the history can be put back.

use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use surrealdb_types::SurrealValue;

use crate::versions::{File, AT_ONCE, OF_FILE};
use crate::{bind, Host, Store};

/// Files that one request brings back to their number of versions.
const FILES: usize = 50;
const DAY: i64 = 24 * 60 * 60 * 1000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Limits {
    per_file: u32,
    /// Older versions go. Without it, age does not count.
    days: Option<u32>,
    /// The compressed bytes of all versions together, equal content counted once.
    all_bytes: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Clean {
    limits: Limits,
    /// Milliseconds since 1970, in UTC.
    now: i64,
}

#[derive(SurrealValue)]
#[surreal(crate = "surrealdb_types")]
struct Old {
    version: String,
    at: i64,
    packed_size: i64,
}

/// One part of the work. The caller asks again while there is more.
pub(crate) async fn clean<H: Host>(
    State(store): State<Store<H>>,
    headers: HeaderMap,
    Json(Clean { limits, now }): Json<Clean>,
) -> Result<Json<Value>, Response> {
    let person = store.host.person(&headers, true).await?;
    let _changing = store.change(&person).await;
    let statement = format!(
        "SELECT computer, project, name FROM
            (SELECT computer, project, name, count() AS number FROM editor_file_versions
             WHERE owner = $auth.account_id GROUP BY computer, project, name)
         WHERE number > $number LIMIT {FILES};"
    );
    let number = bind("number", i64::from(limits.per_file.max(1)));
    let files: Vec<File> = store.host.rows(&person, statement, vec![number]).await?;
    for file in &files {
        store.clean_file(&person, file, &limits).await?;
    }
    let more = store.clean_part(&person, &limits, now).await? || files.len() == FILES;
    Ok(Json(json!({ "more": more })))
}

impl<H: Host> Store<H> {
    /// Removes the versions of a file that are over its number.
    pub(crate) async fn clean_file(
        &self,
        caller: &H::Caller,
        file: &File,
        limits: &Limits,
    ) -> Result<(), Response> {
        let statement = format!(
            "SELECT version, at, packed_size FROM editor_file_versions WHERE {OF_FILE}
             ORDER BY at DESC LIMIT {AT_ONCE} START $number;"
        );
        let mut binds = file.binds();
        binds.push(bind("number", i64::from(limits.per_file.max(1))));
        let old: Vec<Old> = self.host.rows(caller, statement, binds).await?;
        self.remove_old(caller, old).await
    }

    async fn remove_old(&self, caller: &H::Caller, old: Vec<Old>) -> Result<(), Response> {
        let old: Vec<String> = old.into_iter().map(|old| old.version).collect();
        self.remove(caller, &old).await
    }

    /// The oldest versions that are not the newest of their file, before `before`.
    async fn oldest(&self, caller: &H::Caller, before: i64) -> Result<Vec<Old>, Response> {
        let statement = format!(
            "SELECT version, at, packed_size FROM editor_file_versions
             WHERE owner = $auth.account_id AND newest = false AND at < $before ORDER BY at LIMIT {AT_ONCE};"
        );
        self.host.rows(caller, statement, vec![bind("before", before)]).await
    }

    /// Removes a part of what is too old or too much in all, and says whether there is more.
    pub(crate) async fn clean_part(&self, caller: &H::Caller, limits: &Limits, now: i64) -> Result<bool, Response> {
        if let Some(days) = limits.days {
            let old = self.oldest(caller, now.saturating_sub(i64::from(days) * DAY)).await?;
            let more = old.len() == AT_ONCE;
            self.remove_old(caller, old).await?;
            if more {
                return Ok(true);
            }
        }
        let statement = "SELECT VALUE bytes FROM type::record('editor_version_use', $auth.account_id);";
        let bytes: Vec<i64> = self.host.rows(caller, statement.to_owned(), Vec::new()).await?;
        let most = i64::try_from(limits.all_bytes).unwrap_or(i64::MAX);
        let mut over = bytes.first().copied().unwrap_or(0) - most;
        if over <= 0 {
            return Ok(false);
        }
        let mut old = self.oldest(caller, i64::MAX).await?;
        let all = old.len();
        // Shared content frees nothing until its last version goes, so this can need more than one part.
        old.retain(|old| {
            let needed = over > 0;
            over -= old.packed_size;
            needed
        });
        let more = all > 0;
        self.remove_old(caller, old).await?;
        Ok(more)
    }
}
