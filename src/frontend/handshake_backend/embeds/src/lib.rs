//! The calls that find and fetch the files that a note embeds.

use handshake_app_state_search_hits::Hit;
use handshake_asset_resolver::{
    AssetMetadataFetcher, CollectionFuture, ContentFuture, EmbedError, MediaEmbedKind, MediaTier, MetadataFuture,
    ResolvedAssetUrls, EMBED_OPERATION_TIMEOUT, MAX_FULL_IMAGE_BYTES, MAX_METADATA_BYTES,
};
use handshake_backend_loom::{part, LoomBackend};
use handshake_backend_search::{search, Failure};
use handshake_rich_editor_embed_loading::{Answer, EmbedFiles};
use reqwest::{Method, Response};

/// The files of the person's own backend, for one sign-in.
#[derive(Clone)]
pub struct EmbedBackend {
    backend: LoomBackend,
}

impl EmbedBackend {
    pub fn new(backend: LoomBackend) -> Self {
        Self { backend }
    }

    async fn get(&self, path: &str) -> Result<Response, EmbedError> {
        if !self.backend.is_signed_in() {
            return Err(EmbedError::Forbidden("nobody is signed in".to_owned()));
        }
        let sent = self.backend.open(Method::GET, path, EMBED_OPERATION_TIMEOUT, |request| request).await;
        sent.map_err(|error| match error.contains("kind=timeout") {
            true => EmbedError::TimedOut(error),
            false => EmbedError::NetworkError(error),
        })
    }

    async fn bytes(&self, path: &str, limit: usize) -> Result<Vec<u8>, EmbedError> {
        body(self.get(path).await?, limit).await
    }
}

async fn body(mut response: Response, limit: usize) -> Result<Vec<u8>, EmbedError> {
    let status = response.status();
    match status.as_u16() {
        200..=299 => {}
        404 => return Err(EmbedError::NotFound(format!("HTTP {status}"))),
        401 | 403 => return Err(EmbedError::Forbidden(format!("HTTP {status}"))),
        _ => return Err(EmbedError::ServerError(format!("HTTP {status}"))),
    }
    let too_large = || EmbedError::ResourceLimit(format!("more than {limit} bytes"));
    if response.content_length().is_some_and(|length| length > limit as u64) {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    while let Some(piece) = response.chunk().await.map_err(|error| match error.is_timeout() {
        true => EmbedError::TimedOut(error.to_string()),
        false => EmbedError::NetworkError(error.to_string()),
    })? {
        if bytes.len() + piece.len() > limit {
            return Err(too_large());
        }
        bytes.extend_from_slice(&piece);
    }
    Ok(bytes)
}

fn read<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, EmbedError> {
    serde_json::from_slice(bytes).map_err(|error| EmbedError::ServerError(error.to_string()))
}

fn asset(workspace: &str, asset: &str) -> String {
    format!("workspaces/{}/assets/{}", part(workspace), part(asset))
}

fn content(workspace: &str, id: &str, tier: MediaTier) -> String {
    let path = asset(workspace, id) + "/content";
    match tier {
        MediaTier::Full => path,
        _ => format!("{path}?tier={}", tier.as_str()),
    }
}

impl AssetMetadataFetcher for EmbedBackend {
    fn asset_urls(&self, base: &str, workspace: &str, id: &str) -> ResolvedAssetUrls {
        let url = |tier| format!("{base}/{}", content(workspace, id, tier));
        ResolvedAssetUrls {
            content_url: url(MediaTier::Full),
            thumbnail_url: url(MediaTier::Thumbnail),
            preview_url: url(MediaTier::Preview),
            poster_url: url(MediaTier::Poster),
        }
    }

    fn fetch_metadata<'a>(&'a self, workspace: &'a str, id: &'a str) -> MetadataFuture<'a> {
        Box::pin(async move { read(&self.bytes(&asset(workspace, id), MAX_METADATA_BYTES).await?) })
    }

    fn fetch_content<'a>(&'a self, workspace: &'a str, id: &'a str) -> ContentFuture<'a> {
        Box::pin(async move { self.bytes(&content(workspace, id, MediaTier::Full), MAX_FULL_IMAGE_BYTES).await })
    }

    fn fetch_tier<'a>(
        &'a self,
        workspace: &'a str,
        id: &'a str,
        kind: MediaEmbedKind,
        tier: MediaTier,
    ) -> ContentFuture<'a> {
        Box::pin(async move {
            let found = self.bytes(&content(workspace, id, tier), tier.max_body_bytes()).await;
            match found {
                // The small picture is made later than the file. A video is never fetched whole for its still picture.
                Err(EmbedError::NotFound(_)) if tier != MediaTier::Full && kind != MediaEmbedKind::Video => {
                    self.fetch_content(workspace, id).await
                }
                found => found,
            }
        })
    }

    fn fetch_collection<'a>(&'a self, workspace: &'a str, id: &'a str) -> CollectionFuture<'a> {
        let path = format!("workspaces/{}/loom/collections/{}", part(workspace), part(id));
        Box::pin(async move { read(&self.bytes(&path, MAX_METADATA_BYTES).await?) })
    }
}

impl EmbedFiles for EmbedBackend {
    fn find<'a>(&'a self, workspace: &'a str, name: &'a str) -> Answer<'a, Vec<String>> {
        Box::pin(async move {
            let name = name.rsplit(['/', '\\']).next().unwrap_or(name).trim();
            // The search also finds the words in other files; the exact name is taken from what it gives.
            let query = [("q", name), ("source_kinds", "file"), ("limit", "500")];
            let found = search(&self.backend, workspace, &query).await.map_err(|failure| match failure {
                Failure::Refused => EmbedError::Forbidden("the search was refused".to_owned()),
                Failure::Failed(why) => EmbedError::NetworkError(why),
            })?;
            let mut files: Vec<(String, String)> = found.hits.iter().filter_map(|hit| file(hit, name)).collect();
            files.sort_by(|one, other| other.cmp(one));
            Ok(files.into_iter().map(|(_, id)| id).collect())
        })
    }
}

/// When the file came in and its id, if it has this name. The times are all UTC in one form, so their text sorts.
fn file(hit: &Hit, name: &str) -> Option<(String, String)> {
    let text = |field: &str| hit.block.get(field)?.as_str().map(str::to_owned);
    let same = |field: &str| text(field).is_some_and(|found| found.to_lowercase() == name.to_lowercase());
    (same("original_filename") || same("title")).then_some(())?;
    Some((text("imported_at").or_else(|| text("created_at")).unwrap_or_default(), text("asset_id")?))
}
