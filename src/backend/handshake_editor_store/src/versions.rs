//! Keeping, listing, reading, moving and forgetting versions.

use std::io::Read;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::{engine::general_purpose::STANDARD, Engine};
use flate2::read::DeflateDecoder;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use surrealdb_types::{Bytes, RecordId, SurrealValue};

use crate::clean::Limits;
use crate::{bind, invalid, not_there, Binds, Host, Place, Store};

/// The largest file of which a version is taken, whatever the person sets.
const LARGEST_FILE: u64 = 32 * 1024 * 1024;
const LARGEST_BODY: usize = 48 * 1024 * 1024;
const PAGE: i64 = 1000;
/// Versions that change in one statement.
pub(crate) const AT_ONCE: usize = 500;

/// Selects the versions of one file.
pub(crate) const OF_FILE: &str =
    "owner = $auth.account_id AND computer = $computer AND project = $project AND name = $name";

/// Marks the newest version of every file in `$files`.
const MARK_NEWEST: &str = "
    FOR $file IN $files {
        LET $top = (SELECT id, at FROM editor_file_versions WHERE owner = $auth.account_id
            AND computer = $file.computer AND project = $file.project AND name = $file.name
            ORDER BY at DESC LIMIT 1)[0].id;
        UPDATE editor_file_versions SET newest = false WHERE owner = $auth.account_id
            AND computer = $file.computer AND project = $file.project AND name = $file.name
            AND newest = true AND id != $top RETURN NONE;
        IF $top != NONE { UPDATE $top SET newest = true WHERE newest = false RETURN NONE; };
    };";

/// Removes the versions in `$gone`, and every content that no version uses any more.
const REMOVE: &str = "
    LET $old = SELECT id, content, packed_size FROM $gone;
    DELETE $old.id RETURN NONE;
    LET $used = SELECT VALUE content FROM editor_file_versions WHERE content IN $old.content;
    LET $free = SELECT content, math::max(packed_size) AS bytes FROM $old WHERE content NOT IN $used GROUP BY content;
    IF array::len($free) > 0 {
        DELETE $free.content RETURN NONE;
        UPDATE type::record('editor_version_use', $auth.account_id) SET bytes -= math::sum($free.bytes) RETURN NONE;
    };";

#[derive(Debug, Clone, Deserialize, Serialize, SurrealValue)]
#[surreal(crate = "surrealdb_types")]
#[serde(deny_unknown_fields)]
pub(crate) struct File {
    pub(crate) computer: String,
    /// The folder that the person opened.
    pub(crate) project: String,
    /// The path inside it, with `/`.
    pub(crate) name: String,
}

impl File {
    fn check(&self) -> Result<(), Response> {
        let text = |text: &str, most: usize| text.len() <= most && !text.contains('\0');
        if self.computer.is_empty() || !text(&self.computer, 256) || !text(&self.project, 4096) || !text(&self.name, 4096) {
            return Err(invalid("This is not the name of a file."));
        }
        Ok(())
    }

    pub(crate) fn binds(&self) -> Binds {
        vec![
            bind("computer", self.computer.clone()),
            bind("project", self.project.clone()),
            bind("name", self.name.clone()),
        ]
    }
}

#[derive(Deserialize, Serialize, SurrealValue)]
#[surreal(crate = "surrealdb_types")]
struct Version {
    version: String,
    computer: String,
    project: String,
    name: String,
    /// Milliseconds since 1970, in UTC.
    at: i64,
    since: i64,
    why: String,
    /// The saves right before this version that could not be kept.
    missed: i64,
    size: i64,
    /// SHA-256 of the content.
    hash: String,
}

const VERSION: &str = "version, computer, project, name, at, since, why, missed, size, hash";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OfFile {
    file: File,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Files {
    computer: String,
    #[serde(default)]
    start: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Keep {
    version: Version,
    /// The content, compressed with deflate, in Base64.
    packed: String,
    /// The version that this one takes the place of.
    #[serde(default)]
    replaces: Option<String>,
    limits: Limits,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Forget {
    versions: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Move {
    from: File,
    to: File,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ForModel {
    /// The full path of the file.
    path: String,
    #[serde(default)]
    version: Option<String>,
}

pub(crate) fn routes<H: Host>() -> Router<Store<H>> {
    Router::new()
        .route("/account/file-versions/list", post(list::<H>))
        .route("/account/file-versions/files", post(files::<H>))
        .route("/account/file-versions/:id/content", get(content::<H>))
        .route("/account/file-versions/keep", post(keep::<H>).layer(DefaultBodyLimit::max(LARGEST_BODY)))
        .route("/account/file-versions/forget", post(forget::<H>))
        .route("/account/file-versions/forget-file", post(forget_file::<H>))
        .route("/account/file-versions/move", post(moved::<H>))
        .route("/account/file-versions/clean", post(crate::clean::clean::<H>))
        .route("/workspaces/:workspace_id/file-versions/list", post(list_for_model::<H>))
        .route("/workspaces/:workspace_id/file-versions/text", post(text_for_model::<H>))
}

impl<H: Host> Store<H> {
    async fn of_file(&self, caller: &H::Caller, file: &File) -> Result<Vec<Version>, Response> {
        let statement = format!("SELECT {VERSION} FROM editor_file_versions WHERE {OF_FILE} ORDER BY at DESC LIMIT {PAGE};");
        self.host.rows(caller, statement, file.binds()).await
    }

    /// The caller holds the lock of the account.
    pub(crate) async fn remove(&self, caller: &H::Caller, versions: &[String]) -> Result<(), Response> {
        for versions in versions.chunks(AT_ONCE) {
            let statement = format!(
                "{{
                LET $gone = $versions.map(|$version: any| type::record('editor_file_versions', [$auth.account_id, $version]));
                LET $files = SELECT computer, project, name FROM $gone WHERE newest = true GROUP BY computer, project, name;
                {REMOVE}
                {MARK_NEWEST}
                RETURN [true];
                }};"
            );
            self.host.rows::<bool>(caller, statement, vec![bind("versions", versions.to_vec())]).await?;
        }
        Ok(())
    }

    async fn packed(&self, caller: &H::Caller, version: &str) -> Result<Vec<u8>, Response> {
        let statement = "SELECT VALUE content.packed FROM type::record('editor_file_versions', [$auth.account_id, $version]);";
        let rows: Vec<Bytes> = self.host.rows(caller, statement.to_owned(), vec![bind("version", version.to_owned())]).await?;
        rows.into_iter().next().map(|bytes| bytes.to_vec()).ok_or_else(not_there)
    }
}

async fn list<H: Host>(
    State(store): State<Store<H>>,
    headers: HeaderMap,
    Json(OfFile { file }): Json<OfFile>,
) -> Result<Json<Value>, Response> {
    let person = store.host.person(&headers, false).await?;
    Ok(Json(json!({ "versions": store.of_file(&person, &file).await? })))
}

async fn files<H: Host>(
    State(store): State<Store<H>>,
    headers: HeaderMap,
    Json(page): Json<Files>,
) -> Result<Json<Value>, Response> {
    let person = store.host.person(&headers, false).await?;
    let statement = format!(
        "SELECT computer, project, name FROM editor_file_versions
         WHERE owner = $auth.account_id AND computer = $computer AND newest = true
         ORDER BY project, name LIMIT {PAGE} START $start;"
    );
    let binds = vec![bind("computer", page.computer), bind("start", page.start.max(0))];
    let files: Vec<File> = store.host.rows(&person, statement, binds).await?;
    let more = files.len() as i64 == PAGE;
    Ok(Json(json!({ "files": files, "more": more })))
}

async fn content<H: Host>(
    State(store): State<Store<H>>,
    Path(version): Path<String>,
    headers: HeaderMap,
) -> Result<Response, Response> {
    let person = store.host.person(&headers, false).await?;
    let packed = store.packed(&person, &version).await?;
    let mut answer = Response::new(Body::from(packed));
    answer.headers_mut().insert(header::CONTENT_TYPE, header::HeaderValue::from_static("application/octet-stream"));
    Ok(answer)
}

/// The content, when it is what the version says. Also a damaged or swollen packing ends at the largest file.
fn unpack(packed: &[u8], size: u64, hash: &str) -> Option<Vec<u8>> {
    let mut content = Vec::new();
    DeflateDecoder::new(packed).take(size.min(LARGEST_FILE) + 1).read_to_end(&mut content).ok()?;
    (content.len() as u64 == size && hex(&Sha256::digest(&content)) == hash).then_some(content)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

async fn keep<H: Host>(
    State(store): State<Store<H>>,
    headers: HeaderMap,
    Json(keep): Json<Keep>,
) -> Result<Json<Value>, Response> {
    let person = store.host.person(&headers, true).await?;
    let Keep { version, packed, replaces, limits } = keep;
    let file = File { computer: version.computer, project: version.project, name: version.name };
    file.check()?;
    if file.name.is_empty() || !(1..=64).contains(&version.version.len()) || version.missed < 0 {
        return Err(invalid("This version is not complete."));
    }
    let size = u64::try_from(version.size).ok().filter(|size| *size <= LARGEST_FILE);
    let size = size.ok_or_else(|| invalid("The file is too large for the history."))?;
    let hash = version.hash.clone();
    let packed = tokio::task::spawn_blocking(move || {
        let packed = STANDARD.decode(packed).ok()?;
        unpack(&packed, size, &hash).map(|_| packed)
    });
    let packed = packed.await.ok().flatten().ok_or_else(|| invalid("The content of this version arrived damaged."))?;
    let _changing = store.change(&person).await;
    // One statement, so the version is there whole or not at all. Asked twice, it keeps one.
    let statement = format!(
        "{{
        LET $row = type::record('editor_file_versions', [$auth.account_id, $version]);
        IF !record::exists($row) {{
            LET $content = type::record('editor_version_contents', [$auth.account_id, $hash]);
            IF !record::exists($content) {{
                IF array::len((CREATE $content SET owner = $auth.account_id, packed = $packed RETURN VALUE owner)) != 1 {{
                    THROW 'HSK-403-PROTECTED-RESOURCE';
                }};
                IF array::len((UPSERT type::record('editor_version_use', $auth.account_id)
                    SET owner = $auth.account_id, bytes = (bytes ?? 0) + $packed_size RETURN VALUE bytes)) != 1 {{
                    THROW 'HSK-403-PROTECTED-RESOURCE';
                }};
            }};
            IF array::len((CREATE $row SET owner = $auth.account_id, version = $version, computer = $computer,
                project = $project, name = $name, at = $at, since = $since, why = $why, missed = $missed, size = $size,
                hash = $hash, content = $content, packed_size = $packed_size, newest = false RETURN VALUE version)) != 1 {{
                THROW 'HSK-403-PROTECTED-RESOURCE';
            }};
            LET $gone = SELECT VALUE id FROM type::record('editor_file_versions', [$auth.account_id, $replaces])
                WHERE computer = $computer AND project = $project AND name = $name;
            {REMOVE}
            LET $files = [{{ computer: $computer, project: $project, name: $name }}];
            {MARK_NEWEST}
        }};
        RETURN [true];
        }};"
    );
    let mut binds = file.binds();
    binds.extend([
        bind("version", version.version),
        bind("hash", version.hash),
        bind("packed_size", packed.len() as i64),
        bind("packed", Bytes::from(packed)),
        bind("at", version.at),
        bind("since", version.since),
        bind("why", version.why),
        bind("missed", version.missed),
        bind("size", version.size),
        bind("replaces", replaces.unwrap_or_default()),
    ]);
    store.host.rows::<bool>(&person, statement, binds).await?;
    // The version is safe now. What cleaning up does not get done, the next time does.
    if store.clean_file(&person, &file, &limits).await.is_err()
        || store.clean_part(&person, &limits, version.at).await.is_err()
    {
        tracing::warn!(target: "handshake_editor_store", "old versions could not be removed after a save");
    }
    Ok(Json(json!({ "kept": true })))
}

async fn forget<H: Host>(
    State(store): State<Store<H>>,
    headers: HeaderMap,
    Json(Forget { versions }): Json<Forget>,
) -> Result<StatusCode, Response> {
    let person = store.host.person(&headers, true).await?;
    let _changing = store.change(&person).await;
    store.remove(&person, &versions).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn forget_file<H: Host>(
    State(store): State<Store<H>>,
    headers: HeaderMap,
    Json(OfFile { file }): Json<OfFile>,
) -> Result<StatusCode, Response> {
    let person = store.host.person(&headers, true).await?;
    let _changing = store.change(&person).await;
    loop {
        let versions: Vec<String> = store.of_file(&person, &file).await?.into_iter().map(|row| row.version).collect();
        if versions.is_empty() {
            return Ok(StatusCode::NO_CONTENT);
        }
        store.remove(&person, &versions).await?;
    }
}

/// The new name of something at or below `from`. An empty `from` is the whole project.
fn new_name(name: &str, from: &str, to: &str) -> String {
    let rest = name.strip_prefix(from).unwrap_or(name).trim_start_matches('/');
    match (to, rest) {
        ("", rest) => rest.to_owned(),
        (to, "") => to.to_owned(),
        (to, rest) => format!("{to}/{rest}"),
    }
}

#[derive(SurrealValue)]
#[surreal(crate = "surrealdb_types")]
struct Named {
    id: RecordId,
    name: String,
}

/// In parts that are each whole. Asked again after a break, it does the rest.
async fn moved<H: Host>(
    State(store): State<Store<H>>,
    headers: HeaderMap,
    Json(Move { from, to }): Json<Move>,
) -> Result<StatusCode, Response> {
    let person = store.host.person(&headers, true).await?;
    from.check()?;
    to.check()?;
    let inside = from.project == to.project
        && (from.name.is_empty() || to.name == from.name || to.name.starts_with(&format!("{}/", from.name)));
    if from.computer != to.computer || inside || (to.name.is_empty() && !from.name.is_empty()) {
        return Err(invalid("A file or folder cannot move to this place."));
    }
    let _changing = store.change(&person).await;
    loop {
        let statement = format!(
            "SELECT id, name FROM editor_file_versions WHERE owner = $auth.account_id AND computer = $computer
             AND project = $project AND ($name = '' OR name = $name OR string::starts_with(name, $name + '/'))
             LIMIT {AT_ONCE};"
        );
        let rows: Vec<Named> = store.host.rows(&person, statement, from.binds()).await?;
        if rows.is_empty() {
            return Ok(StatusCode::NO_CONTENT);
        }
        let rows: Vec<surrealdb_types::Value> = rows
            .into_iter()
            .map(|row| {
                let to = new_name(&row.name, &from.name, &to.name);
                Renamed { id: row.id, name: row.name, to }.into_value()
            })
            .collect();
        let statement = format!(
            "{{
            FOR $row IN $rows {{
                IF array::len((UPDATE $row.id SET project = $to, name = $row.to RETURN VALUE version)) != 1 {{
                    THROW 'HSK-403-PROTECTED-RESOURCE';
                }};
            }};
            LET $files = array::distinct(array::concat(
                $rows.map(|$row: any| {{ computer: $computer, project: $project, name: $row.name }}),
                $rows.map(|$row: any| {{ computer: $computer, project: $to, name: $row.to }})));
            {MARK_NEWEST}
            RETURN [true];
            }};"
        );
        let mut binds = from.binds();
        binds.extend([bind("to", to.project.clone()), bind("rows", rows)]);
        store.host.rows::<bool>(&person, statement, binds).await?;
    }
}

#[derive(SurrealValue)]
#[surreal(crate = "surrealdb_types")]
struct Renamed {
    id: RecordId,
    name: String,
    to: String,
}

impl<H: Host> Store<H> {
    async fn for_model(&self, headers: &HeaderMap, workspace: &str, path: &str) -> Result<(H::Caller, Vec<Version>), Response> {
        let (reader, places) = self.host.reader(headers, workspace, path).await?;
        let mut versions = Vec::new();
        for Place { project, name } in places {
            let file = File { computer: self.host.computer().to_owned(), project, name };
            versions.extend(self.of_file(&reader, &file).await?);
        }
        versions.sort_by_key(|version| std::cmp::Reverse(version.at));
        Ok((reader, versions))
    }
}

async fn list_for_model<H: Host>(
    State(store): State<Store<H>>,
    Path(workspace): Path<String>,
    headers: HeaderMap,
    Json(asked): Json<ForModel>,
) -> Result<Json<Value>, Response> {
    let (_, versions) = store.for_model(&headers, &workspace, &asked.path).await?;
    Ok(Json(json!({ "versions": versions })))
}

async fn text_for_model<H: Host>(
    State(store): State<Store<H>>,
    Path(workspace): Path<String>,
    headers: HeaderMap,
    Json(asked): Json<ForModel>,
) -> Result<Json<Value>, Response> {
    let (reader, versions) = store.for_model(&headers, &workspace, &asked.path).await?;
    let version = versions.into_iter().find(|version| Some(&version.version) == asked.version.as_ref());
    let version = version.ok_or_else(not_there)?;
    let packed = store.packed(&reader, &version.version).await?;
    let text = tokio::task::spawn_blocking(move || {
        unpack(&packed, version.size as u64, &version.hash).and_then(|content| String::from_utf8(content).ok())
    });
    let text = text.await.ok().flatten().ok_or_else(|| invalid("This version is not UTF-8 text."))?;
    Ok(Json(json!({ "text": text })))
}
