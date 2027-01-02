use std::io;
use std::path::Path;
use std::time::Duration;

use reqwest::header::{CONTENT_RANGE, RANGE};
use reqwest::{redirect::Policy, Client, StatusCode};
use sha2::{Sha256, Sha512};
use tokio::fs::{self, OpenOptions};
use tokio::io::AsyncWriteExt;

use crate::folder::sum_with;
use crate::{Download, InstallError};

/// The pauses, in seconds, before another try.
const WAITS: [u64; 3] = [1, 3, 9];
/// After so many new bytes a line that breaks off gets all its tries again.
const ADVANCE: u64 = 1 << 20;

enum Broken {
    /// Another try can help.
    Later(String),
    Final(InstallError),
}

impl From<io::Error> for Broken {
    fn from(error: io::Error) -> Self {
        Self::Final(error.into())
    }
}

/// Downloads to `file`, from where an earlier call stopped. `progress` gets the number of bytes so far.
pub(crate) async fn fetch(download: &Download, file: &Path, progress: impl Fn(u64)) -> Result<(), InstallError> {
    let client = client(download).map_err(|error| InstallError::Download(error.to_string()))?;
    let resumed = size(file).await > 0;
    whole(&client, download, file, &progress).await?;
    match check(download, file).await {
        Err(InstallError::WrongFile) => fs::remove_file(file).await?,
        done => return done,
    }
    if !resumed {
        return Err(InstallError::WrongFile);
    }
    // The old part may have been the wrong one.
    whole(&client, download, file, &progress).await?;
    let checked = check(download, file).await;
    if checked.is_err() {
        fs::remove_file(file).await?;
    }
    checked
}

fn client(download: &Download) -> reqwest::Result<Client> {
    Client::builder()
        // Only a server on this computer may do without, for the checks of this crate.
        .https_only(!download.url.starts_with("http://127.0.0.1:"))
        .redirect(Policy::limited(5))
        .user_agent("dependency-download/1.0")
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(60))
        .build()
}

async fn size(file: &Path) -> u64 {
    fs::metadata(file).await.map_or(0, |data| data.len())
}

async fn whole(client: &Client, download: &Download, file: &Path, progress: &impl Fn(u64)) -> Result<(), InstallError> {
    let mut waits = WAITS.iter();
    loop {
        let before = size(file).await;
        let why = match go_on(client, download, file, progress).await {
            Ok(()) => return Ok(()),
            Err(Broken::Final(error)) => return Err(error),
            Err(Broken::Later(why)) => why,
        };
        if size(file).await >= before + ADVANCE {
            waits = WAITS.iter();
        }
        let Some(wait) = waits.next() else { return Err(InstallError::Download(why)) };
        tokio::time::sleep(Duration::from_secs(*wait)).await;
    }
}

async fn go_on(client: &Client, download: &Download, file: &Path, progress: &impl Fn(u64)) -> Result<(), Broken> {
    let mut bytes = size(file).await;
    if bytes > download.bytes {
        fs::remove_file(file).await?;
        bytes = 0;
    }
    progress(bytes);
    if bytes == download.bytes {
        return Ok(());
    }
    let mut request = client.get(&download.url);
    if bytes > 0 {
        request = request.header(RANGE, format!("bytes={bytes}-"));
    }
    // Without internet waiting only costs time: the next call goes on.
    let mut answer = request.send().await.map_err(|error| {
        let why = reason(&error);
        let unreachable = error.is_connect() || error.is_timeout();
        Broken::Final(if unreachable { InstallError::Unreachable(why) } else { InstallError::Download(why) })
    })?;
    let status = answer.status();
    if status == StatusCode::RANGE_NOT_SATISFIABLE {
        fs::remove_file(file).await?;
        return Err(Broken::Later("the server does not go on with this file".to_owned()));
    }
    if !status.is_success() {
        let why = format!("the server answered {status}");
        let passing = status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS;
        return Err(if passing { Broken::Later(why) } else { Broken::Final(InstallError::Download(why)) });
    }
    let range = answer.headers().get(CONTENT_RANGE).and_then(|range| range.to_str().ok()).unwrap_or_default();
    let goes_on = status == StatusCode::PARTIAL_CONTENT && range.starts_with(&format!("bytes {bytes}-"));
    let mut options = OpenOptions::new();
    let mut out = if goes_on { options.append(true) } else { options.write(true).truncate(true) }.create(true).open(file).await?;
    if !goes_on {
        bytes = 0;
    }
    let ended = loop {
        match answer.chunk().await {
            Ok(Some(part)) => {
                bytes += part.len() as u64;
                if bytes > download.bytes {
                    drop(out);
                    fs::remove_file(file).await?;
                    return Err(Broken::Final(InstallError::WrongFile));
                }
                out.write_all(&part).await?;
                progress(bytes);
            }
            Ok(None) => break "it broke off".to_owned(),
            Err(error) => break reason(&error),
        }
    };
    out.flush().await?;
    if bytes == download.bytes { Ok(()) } else { Err(Broken::Later(ended)) }
}

/// The last cause says what really happened.
fn reason(error: &reqwest::Error) -> String {
    let mut error: &dyn std::error::Error = error;
    while let Some(source) = error.source() {
        error = source;
    }
    error.to_string()
}

/// Whether it is exactly the file that the list names.
pub(crate) async fn check(download: &Download, file: &Path) -> Result<(), InstallError> {
    if size(file).await != download.bytes {
        return Err(InstallError::WrongFile);
    }
    let file = file.to_owned();
    let (kind, wanted) = download.checksum().ok_or(InstallError::NoChecksum)?;
    let sum = move || if kind == "SHA-512" { sum_with::<Sha512>(&file) } else { sum_with::<Sha256>(&file) };
    let sum = tokio::task::spawn_blocking(sum).await.map_err(io::Error::other)??;
    if sum.eq_ignore_ascii_case(wanted) { Ok(()) } else { Err(InstallError::WrongFile) }
}
