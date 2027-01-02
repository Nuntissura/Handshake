use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use lsp_types::Url;
use referencing::{Retrieve, Uri, SPECIFICATIONS};
use reqwest::redirect::Policy;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex as WaitingMutex;

use crate::read::read;
use crate::schema::Held;
use crate::{Language, Schema};

const LARGEST: u64 = 10 * 1024 * 1024;
/// How many files one schema may consist of.
const MOST: usize = 64;
/// Then it is fetched again; the old one stays when that does not work.
const FRESH: Duration = Duration::from_secs(24 * 60 * 60);
const RETRY: Duration = Duration::from_secs(60);

type Known = (Instant, Result<Arc<Schema>, String>);

/// The schemas that were read, and the folder for what was fetched.
#[derive(Default)]
pub struct Store {
    folder: Option<PathBuf>,
    /// Two documents with the same schema wait for one reading.
    known: Mutex<HashMap<String, Arc<WaitingMutex<Option<Known>>>>>,
}

impl Store {
    /// Without a folder nothing is kept for later.
    pub fn new(folder: Option<PathBuf>) -> Self {
        Self { folder, known: Mutex::default() }
    }

    /// The schema at `address`. Nothing when it is not built in and `trusted` is false: whether the person trusts the
    /// folder of the document decides over what is fetched for it.
    pub async fn schema(&self, address: &Url, trusted: bool) -> Option<Result<Arc<Schema>, String>> {
        let built_in = built_in(address);
        if built_in.is_none() && !trusted {
            return None;
        }
        let key = match written(address) {
            Some(written) => format!("{address} {written:?}"),
            None => address.to_string(),
        };
        Some(self.once(key, async {
            match built_in {
                Some(address) => Schema::new(Held::BuiltIn, &address),
                None => self.load(address).await,
            }
        }).await)
    }

    async fn once(&self, key: String, read: impl std::future::Future<Output = Result<Schema, String>>) -> Result<Arc<Schema>, String> {
        let place = Arc::clone(self.known.lock().unwrap_or_else(PoisonError::into_inner).entry(key).or_default());
        let mut place = place.lock().await;
        if let Some((_, known)) = place.as_ref().filter(|(read, known)| known.is_ok() || read.elapsed() < RETRY) {
            return known.clone();
        }
        let read = read.await.map(Arc::new);
        *place = Some((Instant::now(), read.clone()));
        read
    }

    /// Reads the file and, as long as something in it refers to another one, that too.
    async fn load(&self, address: &Url) -> Result<Schema, String> {
        let mut files = HashMap::from([(address.to_string(), self.read(address).await?)]);
        loop {
            let (address, known) = (address.to_string(), files.clone());
            let built = tokio::task::spawn_blocking(move || build(&address, known));
            let missing = match built.await.map_err(|error| error.to_string())? {
                Ok(schema) => return Ok(schema),
                Err(Problem::Missing(missing)) if files.len() < MOST => missing,
                Err(Problem::Missing(_)) => return Err("the schema consists of too many files".to_owned()),
                Err(Problem::Other(why)) => return Err(why),
            };
            let url = Url::parse(&missing).map_err(|_| format!("the schema refers to {missing}, which is no address"))?;
            let value = self.read(&url).await?;
            files.insert(missing, value);
        }
    }

    async fn read(&self, address: &Url) -> Result<Arc<Value>, String> {
        let text = match address.scheme() {
            "file" => {
                // A name of another computer would send it the sign-in details of the person.
                let path = address.to_file_path().ok().filter(|_| address.host_str().is_none_or(str::is_empty));
                let path = path.ok_or_else(|| format!("the schema {address} is not on this computer"))?;
                blocking(move || read_file(&path)).await.map_err(|why| format!("the schema {address} cannot be read: {why}"))?
            }
            "http" | "https" => self.fetch(address).await?,
            _ => return Err(format!("the schema {address} has an address that cannot be read")),
        };
        // Some have comments.
        let with_comments = || Some(read(Language::Json, &text)?.pop()?.value);
        let value = serde_json::from_str(&text).or_else(|error| with_comments().ok_or(error));
        let mut value: Value = value.map_err(|error| format!("the schema {address} has an error: {error}"))?;
        if let Some(schema) = value.as_object_mut() {
            // As VS Code reads one that does not say its draft.
            schema.entry("$schema").or_insert_with(|| json!("http://json-schema.org/draft-07/schema#"));
        }
        Ok(Arc::new(value))
    }

    async fn fetch(&self, address: &Url) -> Result<String, String> {
        let mut address = address.clone();
        // Many files still name the old form of an address.
        let _ = address.set_scheme("https");
        let kept = self.folder.as_ref().map(|folder| {
            let name: String = Sha256::digest(address.as_str()).iter().map(|byte| format!("{byte:02x}")).collect();
            folder.join(name).with_extension("json")
        });
        if let Some(kept) = kept.clone() {
            let fresh = move || {
                let age = kept.metadata()?.modified()?.elapsed().unwrap_or(FRESH);
                if age < FRESH { read_file(&kept) } else { Err(std::io::ErrorKind::NotFound.into()) }
            };
            if let Ok(text) = blocking(fresh).await {
                return Ok(text);
            }
        }
        let fetched = download(&address).await;
        match (fetched, kept) {
            (Ok(text), Some(kept)) => {
                let copy = text.clone();
                // Without the copy it only has to be fetched again.
                let _ = blocking(move || keep(&kept, &copy)).await;
                Ok(text)
            }
            (Ok(text), None) => Ok(text),
            (Err(why), kept) => {
                let old = async { blocking(move || kept.map_or(Err(std::io::ErrorKind::NotFound.into()), |kept| read_file(&kept))).await };
                old.await.map_err(|_| format!("the schema {address} cannot be fetched: {why}"))
            }
        }
    }
}

enum Problem {
    Missing(String),
    Other(String),
}

/// Gives the files that are there, and remembers the first that is not.
struct Files {
    there: HashMap<String, Arc<Value>>,
    missing: Arc<Mutex<Option<String>>>,
}

impl Retrieve for Files {
    fn retrieve(&self, address: &Uri<String>) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        let address = address.as_str();
        if let Some(value) = self.there.get(address) {
            return Ok(Value::clone(value));
        }
        self.missing.lock().unwrap_or_else(PoisonError::into_inner).get_or_insert_with(|| address.to_owned());
        Err(format!("{address} has not been read yet").into())
    }
}

fn build(address: &str, there: HashMap<String, Arc<Value>>) -> Result<Schema, Problem> {
    let missing = Arc::new(Mutex::new(None));
    let root = there.get(address).map(|value| Value::clone(value)).unwrap_or_default();
    let files = Files { there, missing: Arc::clone(&missing) };
    let registry = SPECIFICATIONS.add(address, referencing::Resource::from_contents(root)).and_then(|builder| builder.retriever(files).prepare());
    let registry = registry.map_err(|error| match missing.lock().unwrap_or_else(PoisonError::into_inner).take() {
        Some(missing) => Problem::Missing(missing),
        None => Problem::Other(format!("the schema {address} cannot be used: {error}")),
    })?;
    Schema::new(Held::Own(registry), address).map_err(Problem::Other)
}

/// The address of a draft of JSON Schema as the registry knows it.
fn built_in(address: &Url) -> Option<String> {
    let rest = address.as_str().split_once("://")?.1.trim_end_matches('#');
    let known = ["http", "https"].map(|scheme| format!("{scheme}://{rest}"));
    known.into_iter().find(|address| rest.starts_with("json-schema.org/") && SPECIFICATIONS.contains_resource(address))
}

/// When a file was written: a schema of the project can change while it is used.
fn written(address: &Url) -> Option<SystemTime> {
    let local = address.scheme() == "file" && address.host_str().is_none_or(str::is_empty);
    address.to_file_path().ok().filter(|_| local)?.metadata().ok()?.modified().ok()
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> std::io::Result<T> + Send + 'static) -> std::io::Result<T> {
    tokio::task::spawn_blocking(work).await.map_err(std::io::Error::other)?
}

fn read_file(path: &Path) -> std::io::Result<String> {
    let mut text = String::new();
    std::fs::File::open(path)?.take(LARGEST + 1).read_to_string(&mut text)?;
    if text.len() as u64 > LARGEST {
        return Err(std::io::Error::other("it is too large"));
    }
    Ok(text.trim_start_matches('\u{feff}').to_owned())
}

fn keep(path: &Path, text: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))?;
    // Two windows of Handshake can fetch the same one.
    let new = path.with_extension(format!("{}.new", std::process::id()));
    std::fs::write(&new, text)?;
    std::fs::rename(new, path)
}

async fn download(address: &Url) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .https_only(true)
        .redirect(Policy::limited(5))
        .user_agent("schema-reader/1.0")
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| error.to_string())?;
    let sent = client.get(address.clone()).send().await.and_then(reqwest::Response::error_for_status);
    let mut answer = sent.map_err(|error| error.without_url().to_string())?;
    let mut text = Vec::new();
    while let Some(part) = answer.chunk().await.map_err(|error| error.without_url().to_string())? {
        text.extend_from_slice(&part);
        if text.len() as u64 > LARGEST {
            return Err("it is too large".to_owned());
        }
    }
    String::from_utf8(text).map(|text| text.trim_start_matches('\u{feff}').to_owned()).map_err(|_| "it is no text".to_owned())
}
