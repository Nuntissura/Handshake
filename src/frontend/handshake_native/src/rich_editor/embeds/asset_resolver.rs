//! Native authenticated asset transport and REST routes.

pub use handshake_asset_resolver::*;
use std::sync::Arc;
use std::time::Duration;

/// `GET /workspaces/{ws}/assets/{id}` — the asset metadata endpoint (verified backend pattern
/// `api/loom.rs get_asset_metadata`). Path components are NOT percent-encoded here because the
/// validated asset id is already constrained to `[A-Za-z0-9._-]` (no path/percent chars), and
/// the workspace id is a backend-owned opaque id; the React code encodes defensively, but the
/// native side has already fail-closed-rejected any id that would need encoding.
pub fn asset_metadata_url(base_url: &str, workspace_id: &str, asset_id: &str) -> String {
    format!("{base_url}/workspaces/{workspace_id}/assets/{asset_id}")
}

/// `GET /workspaces/{ws}/assets/{id}/content` — full-res content bytes.
pub fn asset_content_url(base_url: &str, workspace_id: &str, asset_id: &str) -> String {
    format!(
        "{}/content",
        asset_metadata_url(base_url, workspace_id, asset_id)
    )
}

/// `GET /workspaces/{ws}/assets/{id}/thumbnail` — thumbnail bytes.
pub fn asset_thumbnail_url(base_url: &str, workspace_id: &str, asset_id: &str) -> String {
    format!(
        "{}/thumbnail",
        asset_metadata_url(base_url, workspace_id, asset_id)
    )
}

/// Tier-aware content URL used by the current React parity surface.
pub fn asset_tier_url(
    base_url: &str,
    workspace_id: &str,
    asset_id: &str,
    tier: MediaTier,
) -> String {
    if tier == MediaTier::Full {
        asset_content_url(base_url, workspace_id, asset_id)
    } else {
        format!(
            "{}?tier={}",
            asset_content_url(base_url, workspace_id, asset_id),
            tier.as_str()
        )
    }
}

pub fn collection_url(base_url: &str, workspace_id: &str, collection_id: &str) -> String {
    format!("{base_url}/workspaces/{workspace_id}/loom/collections/{collection_id}")
}

/// The production [`AssetMetadataFetcher`]: a thin wrapper over a `reqwest::Client` that GETs
/// the verified backend metadata endpoint and maps the HTTP status to the typed
/// [`EmbedError`] vocabulary (mirrors the React `resolveEmbedAsset` status handling). It REUSES
/// the existing `handshake_native::backend_client` REST stack (reqwest 0.12, rustls) — NO new
/// HTTP crate is introduced (MT scope). Backend access is read-only GET; no backend code is
/// touched (consume-via-API-only).
#[derive(Clone)]
pub struct ReqwestAssetFetcher {
    client: Option<reqwest::Client>,
    client_init_error: Option<Arc<str>>,
    base_url: String,
    request_timeout: Duration,
    /// MT-154: `/workspaces/:ws/assets/*` and `/workspaces/:ws/loom/collections/*` run as the account
    /// record user. `None` fails every request with "Account login required" before any socket.
    authenticated_context: Option<Arc<crate::local_account::AuthenticatedContext>>,
}

/// Send one embed GET through the canonical authenticated transport, bounded by `request_timeout`.
/// A missing account is a typed [`EmbedError::Forbidden`] raised before any socket opens; a transport
/// timeout keeps its typed [`EmbedError::TimedOut`] mapping.
async fn send_authenticated(
    client: &reqwest::Client,
    account: Option<Arc<crate::local_account::AuthenticatedContext>>,
    url: &str,
    request_timeout: Duration,
    label: &str,
) -> Result<reqwest::Response, EmbedError> {
    let context = account.ok_or_else(|| {
        EmbedError::Forbidden(format!("{label} is not accessible: Account login required"))
    })?;
    handshake_backend_connection::AuthenticatedRequest::new(
        client.clone(),
        Some(context),
        client.get(url).timeout(request_timeout),
    )
    .send()
    .await
    .map_err(|error| {
        if error.contains("kind=timeout") {
            EmbedError::TimedOut(format!("{label} exceeded its transport deadline: {error}"))
        } else {
            EmbedError::NetworkError(format!("{label} failed: {error}"))
        }
    })
}

impl ReqwestAssetFetcher {
    /// Build a fetcher against `base_url` (e.g. `backend_client::BACKEND_BASE_URL`).
    pub fn new(base_url: impl Into<String>) -> Self {
        Self::with_timeouts(
            base_url,
            EMBED_HTTP_CONNECT_TIMEOUT,
            EMBED_OPERATION_TIMEOUT,
        )
    }

    fn with_timeouts(
        base_url: impl Into<String>,
        connect_timeout: Duration,
        request_timeout: Duration,
    ) -> Self {
        let base_url = base_url.into();
        let client = reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .timeout(request_timeout)
            .build();
        match client {
            Ok(client) => Self {
                client: Some(client),
                client_init_error: None,
                base_url,
                request_timeout,
                authenticated_context: None,
            },
            Err(error) => Self {
                client: None,
                client_init_error: Some(Arc::from(error.to_string())),
                base_url,
                request_timeout,
                authenticated_context: None,
            },
        }
    }

    /// MT-154: bind the immutable account context every embed request carries.
    pub fn with_authenticated_context(
        mut self,
        context: Option<Arc<crate::local_account::AuthenticatedContext>>,
    ) -> Self {
        self.authenticated_context = context;
        self
    }

    /// The production fetcher against the hardcoded backend base URL.
    pub fn production() -> Self {
        Self::new(crate::backend_client::BACKEND_BASE_URL)
    }

    /// The REST base this fetcher resolves content/thumbnail URLs against (so the resolver and
    /// the fetcher agree on the base).
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn cloned_client(&self) -> Result<reqwest::Client, EmbedError> {
        self.client.clone().ok_or_else(|| {
            EmbedError::NetworkError(format!(
                "bounded embed HTTP client could not initialize: {}",
                self.client_init_error.as_deref().unwrap_or("unknown error")
            ))
        })
    }
}

fn map_reqwest_error(label: &str, error: reqwest::Error) -> EmbedError {
    if error.is_timeout() {
        EmbedError::TimedOut(format!("{label} exceeded its transport deadline: {error}"))
    } else {
        EmbedError::NetworkError(format!("{label} failed: {error}"))
    }
}

async fn read_bounded_response(
    mut response: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, EmbedError> {
    if let Some(length) = response.content_length() {
        if length > max_bytes as u64 {
            return Err(EmbedError::ResourceLimit(format!(
                "{label} content-length {length} exceeds {max_bytes} bytes"
            )));
        }
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| map_reqwest_error(&format!("{label} body read"), error))?
    {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(EmbedError::ResourceLimit(format!(
                "{label} streamed body exceeds {max_bytes} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn map_response_status(status: reqwest::StatusCode, label: &str) -> Result<(), EmbedError> {
    match status.as_u16() {
        404 => Err(EmbedError::NotFound(format!("{label} not found"))),
        401 | 403 => Err(EmbedError::Forbidden(format!(
            "{label} is not accessible (HTTP {status})"
        ))),
        _ if !status.is_success() => Err(EmbedError::ServerError(format!(
            "{label} request returned HTTP {status}"
        ))),
        _ => Ok(()),
    }
}

fn tier_body_limit(tier: MediaTier, used_original_fallback: bool) -> usize {
    if used_original_fallback {
        MAX_FULL_IMAGE_BYTES
    } else {
        tier.max_body_bytes()
    }
}

impl AssetMetadataFetcher for ReqwestAssetFetcher {
    fn asset_urls(&self, base_url: &str, workspace_id: &str, asset_id: &str) -> ResolvedAssetUrls {
        ResolvedAssetUrls {
            content_url: asset_content_url(base_url, workspace_id, asset_id),
            thumbnail_url: asset_tier_url(base_url, workspace_id, asset_id, MediaTier::Thumbnail),
            preview_url: asset_tier_url(base_url, workspace_id, asset_id, MediaTier::Preview),
            poster_url: asset_tier_url(base_url, workspace_id, asset_id, MediaTier::Poster),
        }
    }


    fn fetch_metadata<'a>(
        &'a self,
        workspace_id: &'a str,
        asset_id: &'a str,
    ) -> MetadataFuture<'a> {
        let url = asset_metadata_url(&self.base_url, workspace_id, asset_id);
        let client = self.cloned_client();
        let account = self.authenticated_context.clone();
        let asset_id = asset_id.to_owned();
        let request_timeout = self.request_timeout;
        Box::pin(async move {
            run_with_deadline(
                request_timeout,
                format!("asset '{asset_id}' metadata request"),
                async move {
                    let client = client?;
                    let response = send_authenticated(
                        &client,
                        account,
                        &url,
                        request_timeout,
                        "asset metadata request",
                    )
                    .await?;
                    let status = response.status();
                    map_response_status(status, &format!("asset '{asset_id}' metadata"))?;
                    let body =
                        read_bounded_response(response, MAX_METADATA_BYTES, "asset metadata")
                            .await?;
                    serde_json::from_slice(&body).map_err(|error| {
                        EmbedError::ServerError(format!("asset metadata body is invalid: {error}"))
                    })
                },
            )
            .await
        })
    }

    fn fetch_content<'a>(&'a self, workspace_id: &'a str, asset_id: &'a str) -> ContentFuture<'a> {
        let url = asset_content_url(&self.base_url, workspace_id, asset_id);
        let client = self.cloned_client();
        let account = self.authenticated_context.clone();
        let asset_id = asset_id.to_owned();
        let request_timeout = self.request_timeout;
        Box::pin(async move {
            run_with_deadline(
                request_timeout,
                format!("asset '{asset_id}' content request"),
                async move {
                    let client = client?;
                    let response = send_authenticated(
                        &client,
                        account,
                        &url,
                        request_timeout,
                        "asset content request",
                    )
                    .await?;
                    let status = response.status();
                    map_response_status(status, &format!("asset content '{asset_id}'"))?;
                    read_bounded_response(response, MAX_FULL_IMAGE_BYTES, "asset content").await
                },
            )
            .await
        })
    }

    fn fetch_tier<'a>(
        &'a self,
        workspace_id: &'a str,
        asset_id: &'a str,
        kind: MediaEmbedKind,
        tier: MediaTier,
    ) -> ContentFuture<'a> {
        let url = asset_tier_url(&self.base_url, workspace_id, asset_id, tier);
        let original_url = asset_content_url(&self.base_url, workspace_id, asset_id);
        let client = self.cloned_client();
        let account = self.authenticated_context.clone();
        let asset_id = asset_id.to_owned();
        let request_timeout = self.request_timeout;
        Box::pin(async move {
            run_with_deadline(
                request_timeout,
                format!("{} tier request for asset '{asset_id}'", tier.as_str()),
                async move {
                    let client = client?;
                    let mut response = send_authenticated(
                        &client,
                        account.clone(),
                        &url,
                        request_timeout,
                        &format!("{} request", tier.as_str()),
                    )
                    .await?;

                    // React parity only falls a single-image thumbnail back to its original. Album and
                    // slideshow grids keep a missing thumbnail typed/visible, and a missing video poster
                    // must never trigger a full video-body download.
                    let used_original_fallback = kind == MediaEmbedKind::Images
                        && tier == MediaTier::Thumbnail
                        && response.status() == reqwest::StatusCode::NOT_FOUND;
                    if used_original_fallback {
                        response = send_authenticated(
                            &client,
                            account,
                            &original_url,
                            request_timeout,
                            &format!("{} fallback content request", tier.as_str()),
                        )
                        .await?;
                    }
                    map_response_status(
                        response.status(),
                        &format!("{} tier for asset '{asset_id}'", tier.as_str()),
                    )?;
                    read_bounded_response(
                        response,
                        tier_body_limit(tier, used_original_fallback),
                        tier.as_str(),
                    )
                    .await
                },
            )
            .await
        })
    }

    fn fetch_collection<'a>(
        &'a self,
        workspace_id: &'a str,
        collection_id: &'a str,
    ) -> CollectionFuture<'a> {
        let url = collection_url(&self.base_url, workspace_id, collection_id);
        let client = self.cloned_client();
        let account = self.authenticated_context.clone();
        let collection_id = collection_id.to_owned();
        let request_timeout = self.request_timeout;
        Box::pin(async move {
            run_with_deadline(
                request_timeout,
                format!("collection '{collection_id}' request"),
                async move {
                    let client = client?;
                    let response = send_authenticated(
                        &client,
                        account,
                        &url,
                        request_timeout,
                        "collection request",
                    )
                    .await?;
                    map_response_status(
                        response.status(),
                        &format!("collection '{collection_id}'"),
                    )?;
                    let body =
                        read_bounded_response(response, MAX_METADATA_BYTES, "collection").await?;
                    serde_json::from_slice(&body).map_err(|error| {
                        EmbedError::ServerError(format!("collection body is invalid: {error}"))
                    })
                },
            )
            .await
        })
    }
}
