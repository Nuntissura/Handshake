//! Another account sees nothing, a broken write leaves nothing, and no limit takes the newest version.

use axum::body::{to_bytes, Body};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use base64::{engine::general_purpose::STANDARD, Engine};
use handshake_editor_store::{Binds, Host, Place};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use surrealdb::engine::local::{Db, RocksDb};
use surrealdb::opt::auth::Record;
use surrealdb::Surreal;
use surrealdb_types::SurrealValue;
use tower::ServiceExt;

const CORE: &str = include_str!("../../../src/backend/handshake_core/src/storage/surreal/schema.surql");

/// Logins, in the place of the ones of handshake_core.
const LOGINS: &str = "
    DEFINE TABLE local_accounts; DEFINE TABLE principals PERMISSIONS FOR select FULL;
    DEFINE TABLE authenticated_sessions PERMISSIONS FOR select WHERE id = $auth.id;
    DEFINE FUNCTION fn::mt109_live_session() { RETURN $auth != NONE; };
    DEFINE ACCESS login ON DATABASE TYPE RECORD SIGNIN (SELECT * FROM type::record('authenticated_sessions', $name));
    CREATE local_accounts:one; CREATE local_accounts:two;
    CREATE principals:person SET principal_kind = 'human_account', delegated_capabilities = ['*'];
    CREATE principals:model SET principal_kind = 'model', delegated_capabilities = ['*'];
    CREATE authenticated_sessions:one SET account_id = local_accounts:one, principal_id = principals:person,
        delegated_capabilities = ['*'], authentication_strength = 'password';
    CREATE authenticated_sessions:two SET account_id = local_accounts:two, principal_id = principals:person,
        delegated_capabilities = ['*'], authentication_strength = 'password';
    CREATE authenticated_sessions:model SET account_id = local_accounts:one, principal_id = principals:model,
        delegated_capabilities = ['*'], authentication_strength = 'model';";

/// The rule of handshake_core for the rows of an account, as it stands there.
fn account_rule() -> &'static str {
    let from = CORE.find("DEFINE FUNCTION OVERWRITE fn::mt154_account_row(").unwrap();
    let length = CORE[from..].find("\n};").unwrap() + 3;
    &CORE[from..from + length]
}

/// Lets every login in as what it says it is, so that only the rules of the rows stand between them.
#[derive(Clone)]
struct Open(Surreal<Db>);

struct Login {
    account: String,
    database: Surreal<Db>,
}

impl Open {
    async fn login(&self, name: &str) -> Login {
        let database = self.0.clone();
        let (access, params) = ("login".to_owned(), json!({ "name": name }));
        let record = Record { namespace: "t".to_owned(), database: "t".to_owned(), access, params };
        database.signin(record).await.unwrap();
        Login { account: if name == "two" { "two" } else { "one" }.to_owned(), database }
    }
}

#[async_trait::async_trait]
impl Host for Open {
    type Caller = Login;

    async fn person(&self, headers: &HeaderMap, _: bool) -> Result<Login, Response> {
        Ok(self.login(headers["login"].to_str().unwrap()).await)
    }

    async fn reader(&self, headers: &HeaderMap, _: &str, path: &str) -> Result<(Login, Vec<Place>), Response> {
        let name = path.strip_prefix("C:\\p\\").ok_or_else(|| StatusCode::FORBIDDEN.into_response())?;
        let place = Place { project: "C:\\p".to_owned(), name: name.to_owned() };
        Ok((self.login(headers["login"].to_str().unwrap()).await, vec![place]))
    }

    fn account(caller: &Login) -> &str {
        &caller.account
    }

    fn computer(&self) -> &str {
        "PC"
    }

    async fn rows<R: SurrealValue + Send + 'static>(
        &self,
        caller: &Login,
        statement: String,
        binds: Binds,
    ) -> Result<Vec<R>, Response> {
        let mut query = caller.database.query(statement);
        for bind in binds {
            query = query.bind(bind);
        }
        let rows = async { query.await?.check()?.take::<Vec<R>>(0) };
        rows.await.map_err(|error| {
            eprintln!("{error}");
            let refused = error.to_string().contains("HSK-403");
            if refused { StatusCode::FORBIDDEN } else { StatusCode::INTERNAL_SERVER_ERROR }.into_response()
        })
    }
}

struct Backend {
    routes: Router,
    /// Sees every row of every account.
    all: Surreal<Db>,
    _folder: tempfile::TempDir,
}

impl Backend {
    async fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        let all = Surreal::new::<RocksDb>(folder.path().join("db")).await.unwrap();
        all.query("DEFINE NAMESPACE t; USE NS t; DEFINE DATABASE t;").await.unwrap().check().unwrap();
        all.use_ns("t").use_db("t").await.unwrap();
        for statements in [LOGINS, account_rule(), handshake_editor_store::SCHEMA] {
            all.query(statements).await.unwrap().check().unwrap();
        }
        Self { routes: handshake_editor_store::routes(Open(all.clone())), all, _folder: folder }
    }

    async fn ask(&self, login: &str, method: &str, path: &str, body: Value) -> (StatusCode, Vec<u8>) {
        let request = Request::builder().method(method).uri(path).header("login", login);
        let request = request.header("content-type", "application/json").body(Body::from(body.to_string())).unwrap();
        let answer = self.routes.clone().oneshot(request).await.unwrap();
        (answer.status(), to_bytes(answer.into_body(), usize::MAX).await.unwrap().into())
    }

    async fn post(&self, login: &str, what: &str, body: Value) -> Value {
        let (status, answer) = self.ask(login, "POST", &format!("/account/{what}"), body).await;
        assert!(status.is_success(), "{what}: {status} {}", String::from_utf8_lossy(&answer));
        serde_json::from_slice(&answer).unwrap_or_default()
    }

    async fn count(&self, table: &str) -> usize {
        let mut answer = self.all.query(format!("SELECT VALUE true FROM {table};")).await.unwrap().check().unwrap();
        answer.take::<Vec<bool>>(0).unwrap().len()
    }

    async fn bytes(&self, login: &str) -> i64 {
        let statement = "SELECT VALUE bytes FROM type::record('editor_version_use', type::record('local_accounts', $login));";
        let mut answer = self.all.query(statement).bind(("login", login.to_owned())).await.unwrap().check().unwrap();
        answer.take::<Vec<i64>>(0).unwrap().first().copied().unwrap_or(0)
    }

    async fn versions(&self, login: &str, name: &str) -> Vec<String> {
        let list = self.post(login, "file-versions/list", json!({ "file": file(name) })).await;
        let versions = list["versions"].as_array().unwrap();
        versions.iter().map(|version| version["version"].as_str().unwrap().to_owned()).collect()
    }
}

fn file(name: &str) -> Value {
    json!({ "computer": "PC", "project": "C:\\p", "name": name })
}

fn packed(content: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut packer = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    packer.write_all(content).unwrap();
    packer.finish().unwrap()
}

fn many() -> Value {
    json!({ "per_file": 50, "days": null, "all_bytes": 1 << 30 })
}

fn version(id: &str, name: &str, at: i64, content: &[u8], limits: Value) -> Value {
    let hash: String = Sha256::digest(content).iter().map(|byte| format!("{byte:02x}")).collect();
    json!({
        "version": {
            "version": id, "computer": "PC", "project": "C:\\p", "name": name, "at": at, "since": at, "why": "saved",
            "missed": 0, "size": content.len(), "hash": hash,
        },
        "packed": STANDARD.encode(packed(content)), "replaces": null, "limits": limits,
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn another_account_sees_nothing_and_a_model_changes_nothing() {
    let backend = Backend::new().await;
    backend.post("one", "file-versions/keep", version("v1", "a.txt", 1, b"secret", many())).await;
    backend.post("one", "own-words/add", json!({ "word": "Cafe\u{301}" })).await;
    let list = backend.post("one", "file-versions/list", json!({ "file": file("a.txt") })).await;
    assert_eq!(list["versions"][0]["size"], 6);
    let (status, content) = backend.ask("one", "GET", "/account/file-versions/v1/content", Value::Null).await;
    assert_eq!((status, content), (StatusCode::OK, packed(b"secret")));

    assert!(backend.versions("two", "a.txt").await.is_empty());
    let files = backend.post("two", "file-versions/files", json!({ "computer": "PC" })).await;
    assert_eq!(files, json!({ "files": [], "more": false }));
    assert_eq!(backend.ask("two", "GET", "/account/file-versions/v1/content", Value::Null).await.0, 404);
    let words = |answer: Vec<u8>| serde_json::from_slice::<Value>(&answer).unwrap()["words"].clone();
    assert_eq!(words(backend.ask("two", "GET", "/account/own-words", Value::Null).await.1), json!([]));
    assert_eq!(words(backend.ask("one", "GET", "/account/own-words", Value::Null).await.1)[0]["word"], "Caf\u{e9}");
    let other = Open(backend.all.clone()).login("two").await.database;
    for table in ["editor_file_versions", "editor_version_contents", "editor_version_use", "editor_own_words"] {
        let count = format!("SELECT count() FROM {table} GROUP ALL; SELECT VALUE owner FROM {table};");
        let mut answer = other.query(count).await.unwrap().check().unwrap();
        let (counted, rows): (Option<i64>, Vec<surrealdb_types::Value>) =
            (answer.take((0, "count")).unwrap(), answer.take(1).unwrap());
        assert_eq!((counted.unwrap_or(0), rows.len()), (0, 0), "{table}");
    }
    // The other account has its own version of the same file, also with the same content and the same id.
    backend.post("two", "file-versions/keep", version("v1", "a.txt", 1, b"secret", many())).await;
    backend.post("two", "file-versions/forget", json!({ "versions": ["v1"] })).await;
    backend.post("two", "file-versions/forget-file", json!({ "file": file("a.txt") })).await;
    assert_eq!(backend.versions("one", "a.txt").await, ["v1"]);

    // A model reads through its workspace, and its login can change nothing, whatever route it finds.
    let asked = json!({ "path": "C:\\p\\a.txt", "version": "v1" });
    let (_, text) = backend.ask("model", "POST", "/workspaces/w/file-versions/text", asked).await;
    assert_eq!(serde_json::from_slice::<Value>(&text).unwrap(), json!({ "text": "secret" }));
    let keep = version("v2", "a.txt", 2, b"planted", many());
    assert_eq!(backend.ask("model", "POST", "/account/file-versions/keep", keep).await.0, 403);
    for (what, body) in [
        ("file-versions/forget", json!({ "versions": ["v1"] })),
        ("file-versions/move", json!({ "from": file("a.txt"), "to": file("b.txt") })),
        ("own-words/remove", json!({ "word": "Caf\u{e9}" })),
        ("own-words/add", json!({ "word": "planted" })),
    ] {
        backend.ask("model", "POST", &format!("/account/{what}"), body).await;
    }
    assert_eq!(backend.versions("one", "a.txt").await, ["v1"]);
    assert_eq!((backend.count("editor_version_contents").await, backend.count("editor_own_words").await), (1, 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_broken_write_leaves_nothing() {
    let backend = Backend::new().await;
    backend.post("one", "file-versions/keep", version("v1", "a.txt", 1, b"one", many())).await;
    let before = backend.bytes("one").await;
    // It breaks at the version, after its content and the count of bytes were written, and at the very end.
    for broken in ["version = 'v2'", "newest = true AND version = 'v2'"] {
        let event = format!("DEFINE EVENT OVERWRITE broken ON editor_file_versions WHEN $after.{broken} THEN {{ THROW 'cut' }};");
        backend.all.query(event.replace("AND version", "AND $after.version")).await.unwrap().check().unwrap();
        let mut keep = version("v2", "a.txt", 2, b"two", many());
        keep["replaces"] = json!("v1");
        assert_eq!(backend.ask("one", "POST", "/account/file-versions/keep", keep).await.0, 500);
        assert_eq!(backend.versions("one", "a.txt").await, ["v1"]);
        assert_eq!((backend.count("editor_version_contents").await, backend.bytes("one").await), (1, before));
    }
    // Content that is not what the version says is not taken.
    let mut damaged = version("v3", "a.txt", 3, b"three", many());
    damaged["packed"] = json!(STANDARD.encode(packed(b"thre")));
    assert_eq!(backend.ask("one", "POST", "/account/file-versions/keep", damaged).await.0, 400);
    backend.all.query("REMOVE EVENT broken ON editor_file_versions;").await.unwrap().check().unwrap();
    let mut keep = version("v2", "a.txt", 2, b"two", many());
    keep["replaces"] = json!("v1");
    backend.post("one", "file-versions/keep", keep.clone()).await;
    backend.post("one", "file-versions/keep", keep).await;
    assert_eq!(backend.versions("one", "a.txt").await, ["v2"]);
    assert_eq!((backend.count("editor_version_contents").await, backend.bytes("one").await), (1, packed(b"two").len() as i64));
}

#[tokio::test(flavor = "multi_thread")]
async fn no_limit_takes_the_newest_version() {
    const DAY: i64 = 24 * 60 * 60 * 1000;
    let backend = Backend::new().await;
    for (at, name) in [(1, "a.txt"), (2, "a.txt"), (3, "a.txt"), (4, "b.txt")] {
        let content = format!("content {at}");
        backend.post("one", "file-versions/keep", version(&format!("v{at}"), name, at, content.as_bytes(), many())).await;
    }
    let all_gone = json!({ "per_file": 1, "days": 1, "all_bytes": 0 });
    let few = json!({ "per_file": 2, "days": null, "all_bytes": 1 << 30 });
    backend.post("one", "file-versions/clean", json!({ "limits": few, "now": 9 })).await;
    assert_eq!(backend.versions("one", "a.txt").await, ["v3", "v2"]);
    for limits in [json!({ "per_file": 50, "days": 1, "all_bytes": 1 << 30 }), all_gone.clone()] {
        while backend.post("one", "file-versions/clean", json!({ "limits": limits, "now": 99 * DAY })).await["more"] == true {}
        assert_eq!(backend.versions("one", "a.txt").await, ["v3"]);
        assert_eq!(backend.versions("one", "b.txt").await, ["v4"]);
    }
    // Also not when it is kept with these limits.
    backend.post("one", "file-versions/keep", version("v5", "a.txt", 200 * DAY, b"five", all_gone)).await;
    assert_eq!(backend.versions("one", "a.txt").await, ["v5"]);
    // When the person removes the newest, the one before it is the newest.
    backend.post("one", "file-versions/keep", version("v6", "a.txt", 201 * DAY, b"six", many())).await;
    backend.post("one", "file-versions/forget", json!({ "versions": ["v6"] })).await;
    let old = json!({ "limits": { "per_file": 50, "days": 1, "all_bytes": 0 }, "now": 999 * DAY });
    while backend.post("one", "file-versions/clean", old.clone()).await["more"] == true {}
    assert_eq!(backend.versions("one", "a.txt").await, ["v5"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn equal_content_is_kept_once_and_a_renamed_file_keeps_its_history() {
    let backend = Backend::new().await;
    backend.post("one", "file-versions/keep", version("v1", "src/a.txt", 1, b"same", many())).await;
    backend.post("one", "file-versions/keep", version("v2", "src/a.txt", 2, b"other", many())).await;
    backend.post("one", "file-versions/keep", version("v3", "srcs/b.txt", 3, b"same", many())).await;
    let (same, other) = (packed(b"same").len() as i64, packed(b"other").len() as i64);
    assert_eq!((backend.count("editor_version_contents").await, backend.bytes("one").await), (2, same + other));
    backend.post("one", "file-versions/forget", json!({ "versions": ["v1"] })).await;
    assert_eq!(backend.ask("one", "GET", "/account/file-versions/v3/content", Value::Null).await.1, packed(b"same"));
    assert_eq!(backend.bytes("one").await, same + other);
    backend.post("one", "file-versions/forget", json!({ "versions": ["v3", "not there"] })).await;
    assert_eq!((backend.count("editor_version_contents").await, backend.bytes("one").await), (1, other));

    backend.post("one", "file-versions/keep", version("v4", "srcs/b.txt", 4, b"more", many())).await;
    // A folder, over a file that was there before with this name, and then the whole project.
    backend.post("one", "file-versions/keep", version("v5", "lib/a.txt", 5, b"before", many())).await;
    backend.post("one", "file-versions/move", json!({ "from": file("src"), "to": file("lib") })).await;
    assert_eq!(backend.versions("one", "lib/a.txt").await, ["v5", "v2"]);
    assert_eq!(backend.versions("one", "srcs/b.txt").await, ["v4"]);
    let to = json!({ "computer": "PC", "project": "D:\\q", "name": "" });
    backend.post("one", "file-versions/move", json!({ "from": file(""), "to": to })).await;
    let files = backend.post("one", "file-versions/files", json!({ "computer": "PC" })).await;
    let names: Vec<_> = files["files"].as_array().unwrap().iter().map(|file| (&file["project"], &file["name"])).collect();
    assert_eq!(json!(names), json!([["D:\\q", "lib/a.txt"], ["D:\\q", "srcs/b.txt"]]));
    // Of the files that came together only the newest version is the newest.
    let marked = "SELECT VALUE version FROM editor_file_versions WHERE newest = true;";
    let mut marked = backend.all.query(marked).await.unwrap().check().unwrap().take::<Vec<String>>(0).unwrap();
    marked.sort();
    assert_eq!(marked, ["v4", "v5"]);
}
