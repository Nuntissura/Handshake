//! A capture of Stage: kept by the backend, then read back and compared byte for byte, and put on a canvas.

use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use handshake_app_state_canvas::{Board, Created, Frame};
use handshake_app_state_stage::{Artifact, Capture, Captured, Refused};
use handshake_backend_canvas::stage::{self, Capture as Reference};
use handshake_backend_loom::{part, LoomBackend};
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const SCHEMA: &str = "hsk.stage.capture.create@1";
const LIMIT: Duration = Duration::from_secs(8);
const PLACE: Frame = Frame { x: 40.0, y: 40.0, w: 200.0, h: 120.0 };

#[derive(Deserialize)]
struct Descriptor {
    artifact_id: String,
    workspace_id: String,
    #[serde(default)]
    sha256: String,
    manifest: Manifest,
    #[serde(default)]
    label: String,
}

#[derive(Deserialize)]
struct Manifest {
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    manifest_ref: String,
}

/// Keeps the capture. With a canvas there is a card for it there afterwards.
pub async fn capture(
    backend: &LoomBackend,
    workspace: &str,
    capture: &Capture,
    canvas: Option<String>,
) -> Result<Captured, Refused> {
    let artifact = keep(backend, workspace, capture).await?;
    let Some(canvas) = canvas else { return Ok(Captured { artifact, card: None }) };
    let board = Board { workspace: workspace.to_owned(), canvas };
    let created = stage::ensure_card(backend, &board, &reference(&artifact, &capture.action), PLACE)
        .await
        .map_err(|error| Refused::Other(format!("the capture is kept, but it could not be put on the canvas: {error}")))?;
    Ok(Captured { artifact, card: Some((board, created)) })
}

/// Takes the card of a capture away again, when nobody is at its canvas any more.
pub async fn take_back(
    backend: &LoomBackend,
    board: &Board,
    created: &Created,
    artifact: &Artifact,
    action: &str,
) -> Result<(), String> {
    stage::take_back(backend, board, created, &reference(artifact, action)).await
}

fn reference(artifact: &Artifact, action: &str) -> Reference {
    Reference::new(artifact.id.clone(), artifact.sha256.clone(), artifact.manifest.clone(), action.to_owned())
}

async fn keep(backend: &LoomBackend, workspace: &str, capture: &Capture) -> Result<Artifact, Refused> {
    let sha256 = hex(&capture.bytes);
    let path = format!("workspaces/{}/stage/artifacts", part(workspace));
    let body = json!({
        "schema_version": SCHEMA,
        "idempotency_key": format!("stage-capture:{}:{sha256}", hex(capture.action.as_bytes())),
        "correlation_id": capture.action,
        "content_kind": capture.kind,
        "label": capture.label,
        "content_type": capture.content_type,
        "content_base64": BASE64.encode(&capture.bytes),
        "source_ref": capture.source,
    });
    let kept: Descriptor = read(reach(backend, Method::POST, &path, Some(&body)).await?)?;
    let path = format!("{path}/{}", part(&kept.artifact_id));
    let found: Descriptor = read(reach(backend, Method::GET, &path, None).await?)?;
    if found.sha256.trim().is_empty() || found.manifest.sha256.trim().is_empty() || found.manifest.manifest_ref.trim().is_empty() {
        return Err(Refused::NoProof);
    }
    let bytes = reach(backend, Method::GET, &format!("{path}/content"), None).await?;
    let same = found.artifact_id == kept.artifact_id
        && found.workspace_id == workspace
        && found.sha256 == sha256
        && found.manifest.sha256 == sha256
        && bytes == capture.bytes;
    if !same {
        return Err(Refused::Other("the backend did not keep exactly what is on Stage".to_owned()));
    }
    let label = match found.label.trim().is_empty() {
        true => format!("stage_capture:{}", found.artifact_id),
        false => found.label,
    };
    Ok(Artifact { id: found.artifact_id, sha256, manifest: found.manifest.manifest_ref, label })
}

async fn reach(backend: &LoomBackend, method: Method, path: &str, body: Option<&Value>) -> Result<Vec<u8>, Refused> {
    let fill = |request: reqwest::RequestBuilder| match body {
        Some(body) => request.json(body),
        None => request,
    };
    let (status, answer) = backend.reach(method, path, LIMIT, fill).await.map_err(Refused::Other)?;
    match status {
        StatusCode::NOT_FOUND | StatusCode::NOT_IMPLEMENTED => Err(Refused::NoRoute(format!("/{path}"))),
        status if status.is_success() => Ok(answer),
        status => Err(Refused::Other(format!("the backend answered {status}: {}", String::from_utf8_lossy(&answer)))),
    }
}

fn read(answer: Vec<u8>) -> Result<Descriptor, Refused> {
    serde_json::from_slice(&answer).map_err(|error| Refused::Other(format!("the answer could not be read: {error}")))
}

fn hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}
