//! The files that a note shows: those of Notes Media first, then those that the backend keeps.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use handshake_asset_resolver::{
    AssetMetadataFetcher, CollectionFuture, ContentFuture, EmbedAssetMetadata, EmbedError, MediaEmbedKind, MediaTier,
    MetadataFuture, ResolvedAssetUrls,
};
use handshake_backend_embeds::EmbedBackend;
use handshake_note_media::Media;
use handshake_note_pane::embed_loading::{Answer, EmbedFiles};

/// Before the id of a file of Notes Media. The ids of the backend have no such begin.
const OWN: &str = "notes-media-";

pub(crate) struct MediaFiles {
    backend: EmbedBackend,
    media: Media,
    /// The files that were asked for, by id.
    found: Mutex<HashMap<String, PathBuf>>,
}

/// Away from the window; the disk may be slow.
async fn on_disk<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T, EmbedError> {
    tokio::task::spawn_blocking(work).await.map_err(|error| EmbedError::MediaLoadFailed(error.to_string()))
}

/// Another one as soon as the file changes, so that an old picture is not shown for it.
fn id_of(path: &Path) -> Option<String> {
    let about = std::fs::metadata(path).ok()?;
    let mut hasher = DefaultHasher::new();
    (path, about.len(), about.modified().ok()).hash(&mut hasher);
    Some(format!("{OWN}{:016x}", hasher.finish()))
}

fn mime_of(path: &Path) -> &'static str {
    let ending = path.extension().and_then(|ending| ending.to_str()).unwrap_or_default().to_ascii_lowercase();
    match ending.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "avif" => "image/avif",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "ogv" => "video/ogg",
        _ => "application/octet-stream",
    }
}

impl MediaFiles {
    pub fn new(backend: EmbedBackend, media: Media) -> Self {
        Self { backend, media, found: Mutex::default() }
    }

    /// `None`: it is a file of the backend.
    fn own(&self, id: &str) -> Option<Result<PathBuf, EmbedError>> {
        id.starts_with(OWN).then(|| {
            let found = self.found.lock().unwrap_or_else(PoisonError::into_inner);
            found.get(id).cloned().ok_or_else(|| EmbedError::NotFound("the file is not in Notes Media".to_owned()))
        })
    }
}

async fn about(path: PathBuf, workspace: &str, id: &str) -> Result<EmbedAssetMetadata, EmbedError> {
    let (file, name) = (path.clone(), path.file_name().and_then(|name| name.to_str()).map(str::to_owned));
    let size = on_disk(move || std::fs::metadata(file).map(|about| about.len())).await?;
    Ok(EmbedAssetMetadata {
        asset_id: id.to_owned(),
        workspace_id: workspace.to_owned(),
        kind: String::new(),
        mime: mime_of(&path).to_owned(),
        original_filename: name,
        content_hash: String::new(),
        size_bytes: size.map_err(|error| EmbedError::NotFound(error.to_string()))?,
        width: None,
        height: None,
    })
}

async fn content(path: PathBuf, limit: usize) -> Result<Vec<u8>, EmbedError> {
    on_disk(move || {
        let fault = |error: std::io::Error| EmbedError::MediaLoadFailed(error.to_string());
        if std::fs::metadata(&path).map_err(fault)?.len() > limit as u64 {
            return Err(EmbedError::ResourceLimit(format!("more than {limit} bytes")));
        }
        std::fs::read(&path).map_err(fault)
    })
    .await?
}

impl AssetMetadataFetcher for MediaFiles {
    fn asset_urls(&self, base: &str, workspace: &str, id: &str) -> ResolvedAssetUrls {
        self.backend.asset_urls(base, workspace, id)
    }

    fn fetch_metadata<'a>(&'a self, workspace: &'a str, id: &'a str) -> MetadataFuture<'a> {
        match self.own(id) {
            Some(path) => Box::pin(async move { about(path?, workspace, id).await }),
            None => self.backend.fetch_metadata(workspace, id),
        }
    }

    fn fetch_content<'a>(&'a self, workspace: &'a str, id: &'a str) -> ContentFuture<'a> {
        match self.own(id) {
            Some(path) => Box::pin(async move { content(path?, MediaTier::Full.max_body_bytes()).await }),
            None => self.backend.fetch_content(workspace, id),
        }
    }

    fn fetch_tier<'a>(
        &'a self,
        workspace: &'a str,
        id: &'a str,
        kind: MediaEmbedKind,
        tier: MediaTier,
    ) -> ContentFuture<'a> {
        match self.own(id) {
            Some(_) if kind == MediaEmbedKind::Video => Box::pin(async {
                Err(EmbedError::NotFound("a video in Notes Media has no still picture".to_owned()))
            }),
            Some(path) => Box::pin(async move { content(path?, MediaTier::Full.max_body_bytes()).await }),
            None => self.backend.fetch_tier(workspace, id, kind, tier),
        }
    }

    fn fetch_collection<'a>(&'a self, workspace: &'a str, id: &'a str) -> CollectionFuture<'a> {
        self.backend.fetch_collection(workspace, id)
    }
}

impl EmbedFiles for MediaFiles {
    fn find<'a>(&'a self, workspace: &'a str, name: &'a str) -> Answer<'a, Vec<String>> {
        Box::pin(async move {
            let (media, wanted) = (self.media.clone(), name.to_owned());
            let own = on_disk(move || {
                let path = media.find(&wanted)?;
                Some((id_of(&path)?, path))
            });
            match own.await? {
                Some((id, path)) => {
                    self.found.lock().unwrap_or_else(PoisonError::into_inner).insert(id.clone(), path);
                    Ok(vec![id])
                }
                None => self.backend.find(workspace, name).await,
            }
        })
    }
}
