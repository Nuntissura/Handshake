use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use handshake_code_editor_helper_catalogue::Release;
use reqwest::{redirect::Policy, Client};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::InstallError;

pub(crate) async fn fetch(release: &Release, file: &Path, progress: impl Fn(u64)) -> Result<(), InstallError> {
    let failed = |error: reqwest::Error| InstallError::Download(error.to_string());
    let client = Client::builder()
        .https_only(true)
        .redirect(Policy::limited(5))
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(60))
        .build()
        .map_err(failed)?;
    let mut answer = client.get(release.url).send().await.and_then(|answer| answer.error_for_status()).map_err(failed)?;
    let mut out = tokio::fs::File::create(file).await?;
    let mut bytes = 0;
    while let Some(part) = answer.chunk().await.map_err(failed)? {
        bytes += part.len() as u64;
        if bytes > release.bytes {
            return Err(InstallError::WrongFile);
        }
        out.write_all(&part).await?;
        progress(bytes);
    }
    out.flush().await?;
    Ok(())
}

/// Whether it is exactly the file of the release.
pub(crate) fn check(release: &Release, file: &Path) -> Result<(), InstallError> {
    let mut file = File::open(file)?;
    if file.metadata()?.len() != release.bytes {
        return Err(InstallError::WrongFile);
    }
    let mut sum = Sha256::new();
    let mut part = vec![0; 1 << 20];
    loop {
        match file.read(&mut part)? {
            0 => break,
            read => sum.update(&part[..read]),
        }
    }
    let sum: String = sum.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
    if sum.eq_ignore_ascii_case(release.sha256) { Ok(()) } else { Err(InstallError::WrongFile) }
}
