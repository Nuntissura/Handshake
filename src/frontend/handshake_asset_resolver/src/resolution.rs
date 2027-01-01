use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use crate::types::*;

/// Validate ONE asset-ref fail-closed (the native mirror of the React `validateAssetRef`,
/// byte-for-byte in CHECK ORDER). Returns `Ok(trimmed_id)` when valid, else the typed
/// [`EmbedError`]. The order matters: a `:` is classified as a drive letter vs a scheme
/// BEFORE the separator/traversal check, exactly as the React code does, so `C:\x` is an
/// `AbsolutePathRejected` and `http://x` is a `SchemeRejected` (not a generic traversal).
pub fn validate_asset_ref(ref_value: &str) -> Result<String, EmbedError> {
    let value = ref_value.trim();
    if value.is_empty() {
        return Err(EmbedError::EmptyRef);
    }
    // A `:` carries either a drive letter (`C:\`, `C:/`) or a scheme (`http://`, `file:`,
    // `javascript:`); a real asset id never contains `:`.
    if value.contains(':') {
        if looks_like_drive_letter(value) {
            return Err(EmbedError::AbsolutePathRejected(value.to_owned()));
        }
        return Err(EmbedError::SchemeRejected(value.to_owned()));
    }
    if value.starts_with('/') || value.starts_with('\\') {
        return Err(EmbedError::AbsolutePathRejected(value.to_owned()));
    }
    // MC-003: reject `..` (traversal) as a SUBSTRING ANYWHERE, plus any path separator. This
    // catches `..hidden/secret`, `a..b`, and `../../etc/passwd` — not just a leading `..`.
    if value.contains('/') || value.contains('\\') || value.contains("..") {
        return Err(EmbedError::TraversalRejected(value.to_owned()));
    }
    if value.len() > ASSET_ID_MAX_LENGTH || !is_valid_asset_id_pattern(value) {
        return Err(EmbedError::InvalidRef(value.to_owned()));
    }
    Ok(value.to_owned())
}

/// True for a `C:\…` / `C:/…` drive-letter prefix (mirrors the React `/^[A-Za-z]:[\\/]/`).
fn looks_like_drive_letter(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

/// True when `value` matches the asset-id pattern `^[A-Za-z0-9][A-Za-z0-9._-]*$` (mirrors the
/// React `ASSET_ID_PATTERN`): an opaque id with no separators/colons/spaces.
fn is_valid_asset_id_pattern(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
}

/// Parse an album/slideshow `ref_value` into its ordered asset-id sequence (mirrors the React
/// `parseAssetRefList`): split on `,`, trim each, drop empties. The returned entries are the
/// RAW (un-validated) ids; the resolver validates each individually so one bad member becomes
/// a per-item error chip while the rest of the sequence still renders.
pub fn parse_asset_ref_list(ref_value: &str) -> Vec<String> {
    ref_value
        .split(',')
        .map(|part| part.trim().to_owned())
        .filter(|part| !part.is_empty())
        .collect()
}

pub fn collection_ref_id(ref_value: &str) -> Option<&str> {
    ref_value
        .trim()
        .strip_prefix(COLLECTION_REF_PREFIX)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// A boxed, `Send` future yielding fetched asset metadata, returned by
/// [`AssetMetadataFetcher::fetch_metadata`]. Spelled out (rather than the `async-trait` macro)
/// so this module adds ZERO new dependency families — the resolution path stays on the crate's
/// existing asynchronous runtime.
pub type MetadataFuture<'a> =
    Pin<Box<dyn Future<Output = Result<EmbedAssetMetadata, EmbedError>> + Send + 'a>>;

/// A boxed, `Send` future yielding fetched asset CONTENT bytes (the raw image/video bytes from
/// `GET /workspaces/{ws}/assets/{id}/content`), returned by [`AssetMetadataFetcher::fetch_content`].
/// These are the bytes the image-embed pipeline decodes off-thread (MC-001) into a texture.
pub type ContentFuture<'a> = Pin<Box<dyn Future<Output = Result<Vec<u8>, EmbedError>> + Send + 'a>>;

pub type CollectionFuture<'a> =
    Pin<Box<dyn Future<Output = Result<EmbedCollection, EmbedError>> + Send + 'a>>;

/// The transport an async resolution uses to fetch asset metadata AND content bytes. A trait
/// (rather than a hard `reqwest` call) so the FULL resolution + content-fetch + decode path —
/// the kind/mime check, the caching skip, the typed error mapping, the concurrency cap, the
/// content GET that feeds the off-thread decode — is unit-testable with a COUNTED in-memory mock
/// (AC-9 second-render-no-refetch, MC-002 concurrency, the kind-mismatch test, the
/// content->decode->texture wiring) WITHOUT a backend. The production implementation
/// is supplied by the host.
pub trait AssetMetadataFetcher: Send + Sync {
    fn asset_urls(
        &self,
        base_url: &str,
        workspace_id: &str,
        asset_id: &str,
    ) -> ResolvedAssetUrls;

    /// Fetch the asset metadata for `(workspace_id, asset_id)`. The id is ALREADY validated by
    /// [`validate_asset_ref`] before this is called. Returns the typed metadata or a typed
    /// [`EmbedError`] (NotFound / Forbidden / ServerError / NetworkError).
    fn fetch_metadata<'a>(&'a self, workspace_id: &'a str, asset_id: &'a str)
        -> MetadataFuture<'a>;

    /// Fetch the raw CONTENT bytes for `(workspace_id, asset_id)` (`GET .../content`). These feed
    /// the off-thread image decode (MC-001). The id is ALREADY validated before this is called.
    ///
    /// The DEFAULT impl returns a typed [`EmbedError::MediaLoadFailed`] so a metadata-only mock
    /// (one that only proves the resolution/validation path) does not have to implement content
    /// fetching; the image-content pipeline (and its dedicated mock) overrides this. The
    /// production transport overrides it with a real fetch.
    fn fetch_content<'a>(&'a self, _workspace_id: &'a str, asset_id: &'a str) -> ContentFuture<'a> {
        let asset_id = asset_id.to_owned();
        Box::pin(async move {
            Err(EmbedError::MediaLoadFailed(format!(
                "fetcher does not provide content bytes for asset '{asset_id}'"
            )))
        })
    }

    /// Fetch a bounded presentation tier for a validated media kind. `kind` is part of the
    /// transport contract so production fallback policy cannot accidentally treat a video poster
    /// or an album-grid thumbnail like a single-image thumbnail. The default preserves
    /// compatibility for focused metadata mocks.
    fn fetch_tier<'a>(
        &'a self,
        workspace_id: &'a str,
        asset_id: &'a str,
        _kind: MediaEmbedKind,
        _tier: MediaTier,
    ) -> ContentFuture<'a> {
        self.fetch_content(workspace_id, asset_id)
    }

    /// Resolve backend-owned album/slideshow membership.
    fn fetch_collection<'a>(
        &'a self,
        _workspace_id: &'a str,
        collection_id: &'a str,
    ) -> CollectionFuture<'a> {
        let collection_id = collection_id.to_owned();
        Box::pin(async move {
            Err(EmbedError::ServerError(format!(
                "fetcher does not provide collection '{collection_id}'"
            )))
        })
    }
}

/// Resolve ONE media asset fail-closed: validate the ref, fetch metadata through `fetcher`,
/// check the mime family against `kind`, and build the content/thumbnail URLs. Every failure
/// is a typed [`EmbedError`] — never a panic. This is the native mirror of `resolveEmbedAsset`.
///
/// The base URL is forwarded to the host after metadata validation succeeds.
pub async fn resolve_one(
    kind: MediaEmbedKind,
    workspace_id: &str,
    ref_value: &str,
    base_url: &str,
    fetcher: &dyn AssetMetadataFetcher,
) -> Result<ResolvedAsset, EmbedError> {
    resolve_one_with_timeout(
        kind,
        workspace_id,
        ref_value,
        base_url,
        fetcher,
        EMBED_OPERATION_TIMEOUT,
    )
    .await
}

async fn resolve_one_with_timeout(
    kind: MediaEmbedKind,
    workspace_id: &str,
    ref_value: &str,
    base_url: &str,
    fetcher: &dyn AssetMetadataFetcher,
    operation_timeout: Duration,
) -> Result<ResolvedAsset, EmbedError> {
    if workspace_id.trim().is_empty() {
        return Err(EmbedError::NoWorkspace);
    }
    let asset_id = validate_asset_ref(ref_value)?;
    let metadata = run_with_deadline(
        operation_timeout,
        format!("resolving metadata for asset '{asset_id}'"),
        fetcher.fetch_metadata(workspace_id, &asset_id),
    )
    .await?;
    if metadata.asset_id != asset_id {
        return Err(EmbedError::ServerError(format!(
            "asset metadata id '{}' does not match requested '{asset_id}'",
            metadata.asset_id
        )));
    }
    if metadata.workspace_id != workspace_id {
        return Err(EmbedError::ServerError(format!(
            "asset metadata workspace '{}' does not match requested '{workspace_id}'",
            metadata.workspace_id
        )));
    }
    if metadata.mime.trim().is_empty() {
        return Err(EmbedError::ServerError(format!(
            "asset '{asset_id}' metadata has an empty mime"
        )));
    }
    if !kind.mime_matches(&metadata.mime) {
        return Err(EmbedError::KindMismatch(format!(
            "asset '{asset_id}' is '{}', which does not match the '{}' embed kind",
            metadata.mime,
            kind.ref_kind()
        )));
    }
    let urls = fetcher.asset_urls(base_url, workspace_id, &asset_id);
    Ok(ResolvedAsset {
        content_url: urls.content_url,
        thumbnail_url: urls.thumbnail_url,
        preview_url: urls.preview_url,
        poster_url: urls.poster_url,
        asset: metadata,
    })
}

pub async fn run_with_deadline<T, F>(
    deadline: Duration,
    label: String,
    future: F,
) -> Result<T, EmbedError>
where
    F: Future<Output = Result<T, EmbedError>>,
{
    tokio::time::timeout(deadline, future)
        .await
        .unwrap_or_else(|_| {
            Err(EmbedError::TimedOut(format!(
                "{label} exceeded {deadline:?}"
            )))
        })
}

/// One member of a resolved album/slideshow sequence: its (validated-or-raw) ref and its
/// resolution state. A broken member is a per-item `Err` so the rest of the sequence still
/// renders (fail-closed per item, not all-or-nothing blanking) — mirrors `EmbedSequenceItem`.
#[derive(Debug, Clone)]
pub struct SequenceItem {
    /// The member ref as it appeared in the comma list.
    pub ref_value: String,
    /// This member's resolution outcome.
    pub resolution: Result<ResolvedAsset, EmbedError>,
}

/// Owns the per-member tasks spawned by [`resolve_sequence`]. Dropping the parent resolution
/// future (for example on workspace rebind or timeout) aborts every still-running member instead
/// of detaching background HTTP work from the editor that requested it.
struct SequenceTaskSet(Vec<tokio::task::JoinHandle<SequenceItem>>);

impl Drop for SequenceTaskSet {
    fn drop(&mut self) {
        for task in self.0.drain(..) {
            task.abort();
        }
    }
}

/// Resolve an album/slideshow ordered sequence with a BOUNDED concurrency of
/// [`MAX_CONCURRENT_RESOLUTIONS`] (MC-002): the members resolve in parallel but at most six
/// metadata fetches are in flight at once, gated by a [`tokio::sync::Semaphore`]. An empty
/// list and an oversized list (`> MAX_SEQUENCE_ITEMS`) are themselves typed errors (the
/// caller renders the whole-sequence error chip). Mirrors `resolveEmbedSequence`.
pub async fn resolve_sequence(
    kind: MediaEmbedKind,
    workspace_id: &str,
    ref_value: &str,
    base_url: &str,
    fetcher: Arc<dyn AssetMetadataFetcher>,
) -> Result<Vec<SequenceItem>, EmbedError> {
    resolve_sequence_with_budget(
        kind,
        workspace_id,
        ref_value,
        base_url,
        fetcher,
        Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_RESOLUTIONS)),
    )
    .await
}

/// Runtime variant using the editor's shared media budget. The same six permits are also used by
/// single metadata, tier-body, and decode work, so multiple embeds cannot each create a private
/// six-request fan-out.
pub async fn resolve_sequence_with_budget(
    kind: MediaEmbedKind,
    workspace_id: &str,
    ref_value: &str,
    base_url: &str,
    fetcher: Arc<dyn AssetMetadataFetcher>,
    semaphore: Arc<tokio::sync::Semaphore>,
) -> Result<Vec<SequenceItem>, EmbedError> {
    resolve_sequence_with_budget_and_timeout(
        kind,
        workspace_id,
        ref_value,
        base_url,
        fetcher,
        semaphore,
        EMBED_OPERATION_TIMEOUT,
    )
    .await
}

async fn resolve_sequence_with_budget_and_timeout(
    kind: MediaEmbedKind,
    workspace_id: &str,
    ref_value: &str,
    base_url: &str,
    fetcher: Arc<dyn AssetMetadataFetcher>,
    semaphore: Arc<tokio::sync::Semaphore>,
    operation_timeout: Duration,
) -> Result<Vec<SequenceItem>, EmbedError> {
    run_with_deadline(
        operation_timeout,
        format!("resolving {} sequence", kind.ref_kind()),
        resolve_sequence_with_budget_inner(
            kind,
            workspace_id,
            ref_value,
            base_url,
            fetcher,
            semaphore,
        ),
    )
    .await
}

async fn resolve_sequence_with_budget_inner(
    kind: MediaEmbedKind,
    workspace_id: &str,
    ref_value: &str,
    base_url: &str,
    fetcher: Arc<dyn AssetMetadataFetcher>,
    semaphore: Arc<tokio::sync::Semaphore>,
) -> Result<Vec<SequenceItem>, EmbedError> {
    if workspace_id.trim().is_empty() {
        return Err(EmbedError::NoWorkspace);
    }
    let refs = if let Some(collection_id) = collection_ref_id(ref_value) {
        let collection_id = validate_asset_ref(collection_id)?;
        let _permit = Arc::clone(&semaphore)
            .acquire_owned()
            .await
            .map_err(|_| EmbedError::ServerError("embed work budget closed".to_owned()))?;
        let collection = fetcher
            .fetch_collection(workspace_id, &collection_id)
            .await?;
        if collection.collection_id != collection_id {
            return Err(EmbedError::ServerError(format!(
                "collection response id '{}' does not match requested '{collection_id}'",
                collection.collection_id
            )));
        }
        collection.members
    } else {
        parse_asset_ref_list(ref_value)
    };
    if refs.is_empty() {
        return Err(EmbedError::EmptyRef);
    }
    if refs.len() > MAX_SEQUENCE_ITEMS {
        return Err(EmbedError::InvalidRef(format!(
            "sequence has {} members; the maximum is {MAX_SEQUENCE_ITEMS}",
            refs.len()
        )));
    }

    let mut handles = SequenceTaskSet(Vec::with_capacity(refs.len()));
    for member in refs {
        let sem = Arc::clone(&semaphore);
        let fetcher = Arc::clone(&fetcher);
        let workspace_id = workspace_id.to_owned();
        let base_url = base_url.to_owned();
        handles.0.push(tokio::spawn(async move {
            // Hold a permit for the whole member resolution so at most six run concurrently.
            let _permit = match sem.acquire_owned().await {
                Ok(permit) => permit,
                Err(_) => {
                    return SequenceItem {
                        ref_value: member,
                        resolution: Err(EmbedError::ServerError(
                            "embed work budget closed".to_owned(),
                        )),
                    };
                }
            };
            let resolution =
                resolve_one(kind, &workspace_id, &member, &base_url, fetcher.as_ref()).await;
            SequenceItem {
                ref_value: member,
                resolution,
            }
        }));
    }

    let mut items = Vec::with_capacity(handles.0.len());
    // Await by mutable reference so every handle remains owned by `SequenceTaskSet`; if this
    // parent future is cancelled while one member is awaited, Drop still aborts that member too.
    for handle in &mut handles.0 {
        match handle.await {
            Ok(item) => items.push(item),
            // A spawned member task panicked (should not happen — resolve_one never panics);
            // surface it as a typed server error for that member rather than aborting the set.
            Err(join_err) => items.push(SequenceItem {
                ref_value: String::new(),
                resolution: Err(EmbedError::ServerError(format!(
                    "embed member task failed: {join_err}"
                ))),
            }),
        }
    }
    Ok(items)
}
