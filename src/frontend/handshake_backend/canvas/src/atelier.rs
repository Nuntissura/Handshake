//! Something from Atelier as a card on a canvas. It lies there once, and it first gets a block when it has none.
//!
//! An error is the end of a sentence for the person. What went wrong exactly is in the log.

use std::path::PathBuf;
use std::time::Duration;

use base64::Engine as _;
use handshake_app_state_atelier_item::{sheet_character_ref, AtelierItemKind, AtelierRef};
use handshake_app_state_canvas::{Board, Created, Frame};
use handshake_backend_loom::{filled, part, rows, text, LoomBackend};
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

use crate::{accepted, wire, QUICK};

const IMPORT: Duration = Duration::from_secs(120);
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
const TOO_LARGE: &str = "its file is larger than the 64 MiB import limit";
/// The most items one card names.
const MAX_ITEMS: usize = 32;

/// Two drops of the same item at once would both find no card.
static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn failed(reason: &'static str) -> impl FnOnce(String) -> String {
    move |error| {
        tracing::warn!(%error, reason, "something from Atelier was not put on the canvas");
        reason.to_owned()
    }
}

pub async fn place(backend: &LoomBackend, board: &Board, item: &AtelierRef, frame: Frame) -> Result<Created, String> {
    const NOT_PLACED: &str = "the canvas did not accept it; try again";
    if backend.account_id().is_none() {
        return Err("you are not signed in".to_owned());
    }
    let _only = ONE_AT_A_TIME.lock().await;
    let entry = item.stored_ref();
    let names_it = |card: &Value| wire::atelier_refs(card).contains(&entry);
    if let Some((card, _)) = find(backend, board, names_it).await.map_err(failed(NOT_PLACED))? {
        return Ok(card);
    }
    let block = match &item.loom_block_id {
        Some(block) => check_block(backend, &board.workspace, block, item.item_kind).await?,
        None => make_block(backend, &board.workspace, item).await?,
    };
    let shows_it = |card: &Value| card.get("placed_block_id").and_then(Value::as_str) == Some(block.as_str());
    if let Some((card, named)) = find(backend, board, shows_it).await.map_err(failed(NOT_PLACED))? {
        if named.contains(&entry) {
            return Ok(card);
        }
        if named.len() >= MAX_ITEMS {
            // The card of the character is the right one for its sheet, also when it cannot name this version.
            return match item.item_kind {
                AtelierItemKind::CharacterSheet => Ok(card),
                _ => Err("its card already names 32 Atelier items, the most one card holds".to_owned()),
            };
        }
        let body = json!({ "add_atelier_refs": [entry] });
        let added =
            backend.change(Method::PATCH, &board.workspace, &crate::card_route(&card.placement), Some(&body)).await;
        added.map_err(failed("its card is there, but the card could not record it; try again"))?;
        return Ok(card);
    }
    let run = uuid::Uuid::new_v4().to_string();
    let body = crate::with_frame(json!({ "placed_block_id": block, "atelier_refs": [entry] }), frame);
    let path = format!("workspaces/{}/loom/{}/placements", board.workspace, crate::route(board));
    let sent = backend
        .reach(Method::POST, &path, QUICK, |request| {
            request
                .header("x-hsk-actor-id", "handshake-native-atelier-drop")
                .header("x-hsk-actor-kind", "operator")
                .header("x-hsk-kernel-task-run-id", &run)
                .header("x-hsk-session-run-id", &run)
                .json(&body)
        })
        .await;
    // What lies on the canvas now is the answer. Only a clear yes makes this request the one that put it there.
    if let Some((card, _)) = find(backend, board, shows_it).await.map_err(failed(NOT_PLACED))? {
        let by_request = sent.is_ok_and(|(status, _)| status.is_success());
        return Ok(Created { by_request, ..card });
    }
    let error = match sent {
        Ok((status, _)) => format!("no card appeared after status {status}"),
        Err(error) => format!("no card appeared and no answer came: {error}"),
    };
    Err(failed(NOT_PLACED)(error))
}

async fn find(
    backend: &LoomBackend,
    board: &Board,
    fits: impl Fn(&Value) -> bool,
) -> Result<Option<(Created, Vec<String>)>, String> {
    let answer = backend.get(&board.workspace, &crate::route(board), &[]).await?;
    let cards = rows(answer.get("placements").unwrap_or(&Value::Null), "placements")?;
    let Some(card) = cards.iter().find(|card| fits(card)) else { return Ok(None) };
    Ok(Some((Created { by_request: false, ..wire::created(card)? }, wire::atelier_refs(card))))
}

/// Atelier says which block the item has. That block has to be here and of the right kind.
async fn check_block(
    backend: &LoomBackend,
    workspace: &str,
    id: &str,
    kind: AtelierItemKind,
) -> Result<String, String> {
    const NOT_CHECKED: &str = "its Atelier block could not be checked; try again";
    let path = format!("workspaces/{workspace}/loom/blocks/{}", part(id));
    let (status, body) =
        backend.reach(Method::GET, &path, QUICK, |request| request).await.map_err(failed(NOT_CHECKED))?;
    if status == StatusCode::NOT_FOUND {
        return Err("it is already linked to a block in another workspace, or to one that no longer exists, \
                    so it cannot be placed here"
            .to_owned());
    }
    let check = || -> Result<(), String> {
        let block = accepted(&Method::GET, status, &body)?;
        let expected = match kind {
            AtelierItemKind::Media => "file",
            AtelierItemKind::Character => "ckc_character",
            _ => return Err(format!("{} has no block of its own", kind.badge())),
        };
        let has_source = filled(&block, "document_id")?.or(filled(&block, "asset_id")?).is_some();
        match (text(&block, "block_id")?, text(&block, "content_type")?) == (id, expected) && has_source {
            true => Ok(()),
            false => Err(format!("block {id} is not a {expected} with a document or a file")),
        }
    };
    check().map_err(failed(NOT_CHECKED))?;
    Ok(id.to_owned())
}

async fn make_block(backend: &LoomBackend, workspace: &str, item: &AtelierRef) -> Result<String, String> {
    const NOT_MADE: &str = "its canvas card could not be created; try again";
    match item.item_kind {
        AtelierItemKind::Media => import(backend, workspace, item).await,
        AtelierItemKind::Character => character(backend, workspace, item).await.map_err(failed(NOT_MADE)),
        AtelierItemKind::CharacterSheet => {
            let id = sheet_character_ref(&item.item_id);
            let id = id.ok_or("its character could not be read from the sheet reference")?;
            let name = item.label.rsplit_once(" sheet v").map_or(item.label.as_str(), |(name, _)| name);
            let item = AtelierRef::new(id, AtelierItemKind::Character, name);
            character(backend, workspace, &item).await.map_err(failed(NOT_MADE))
        }
        AtelierItemKind::MediaAlbum | AtelierItemKind::Folder | AtelierItemKind::SourceUrl => {
            Err("only media, characters and character sheets can be placed on a canvas".to_owned())
        }
    }
}

/// The note that stands for a character. Its id follows from the account, the workspace and the character, so the same
/// character gets the same note again.
async fn character(backend: &LoomBackend, workspace: &str, item: &AtelierRef) -> Result<String, String> {
    const PAGE: usize = 500;
    let account = backend.account_id().unwrap_or_default();
    let digest = Sha256::digest(format!("{account}\n{workspace}\n{}\n{}", item.ref_kind(), item.item_id));
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    let id = uuid::Builder::from_random_bytes(bytes).into_uuid().to_string();
    let mut offset = 0;
    loop {
        let (limit, from) = (PAGE.to_string(), offset.to_string());
        let query = [("content_type", "note"), ("limit", limit.as_str()), ("offset", from.as_str())];
        let page = backend.get(workspace, "views/all", &query).await?;
        let blocks = rows(page.get("blocks").unwrap_or(&Value::Null), "blocks")?;
        if blocks.iter().any(|block| block.get("block_id").and_then(Value::as_str) == Some(id.as_str())) {
            return Ok(id);
        }
        if blocks.len() < PAGE {
            break;
        }
        offset += PAGE;
    }
    let title = format!("{}: {} ({})", item.item_kind.badge(), item.label, item.item_id);
    let note = json!({ "block_id": id, "content_type": "note", "title": title });
    backend.change(Method::POST, workspace, "blocks", Some(&note)).await?;
    Ok(id)
}

fn mime(bytes: &[u8]) -> Option<&'static str> {
    if let Ok(format) = image::guess_format(bytes) {
        return Some(format.to_mime_type());
    }
    if bytes.get(4..8) == Some(b"ftyp".as_slice()) {
        return Some("video/mp4");
    }
    bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]).then_some("video/webm")
}

async fn file(path: PathBuf) -> Result<Vec<u8>, String> {
    let read = tokio::task::spawn_blocking(move || match std::fs::metadata(&path)?.len() > MAX_FILE_BYTES {
        true => Ok(None),
        false => std::fs::read(&path).map(Some),
    });
    match read.await {
        Ok(Ok(Some(bytes))) => Ok(bytes),
        Ok(Ok(None)) => Err(TOO_LARGE.to_owned()),
        Ok(Err::<_, std::io::Error>(_)) | Err(_) => Err("its file could not be read on this computer".to_owned()),
    }
}

async fn import(backend: &LoomBackend, workspace: &str, item: &AtelierRef) -> Result<String, String> {
    const NOT_IMPORTED: &str = "the import did not finish; try again";
    const NOT_LINKED: &str = "Atelier could not record its new block; try again";
    let in_album = item.item_id.strip_prefix("atelier://media/").and_then(|id| uuid::Uuid::parse_str(id).ok());
    let held_by_atelier = in_album.is_none() && item.source_path.as_ref().is_some_and(|path| path.contains("://"));
    let body = if held_by_atelier {
        json!({ "intake_item_id": item.item_id })
    } else {
        let bytes = match (in_album, &item.source_path) {
            (Some(asset), _) => {
                const NOT_READ: &str = "its file could not be read from Atelier; try again";
                let path = format!("atelier/media-assets/{asset}/bytes");
                let read = backend.reach(Method::GET, &path, IMPORT, |request| request).await;
                let (status, bytes) = read.map_err(failed(NOT_READ))?;
                match status.is_success() {
                    true => bytes,
                    false => return Err(failed(NOT_READ)(format!("GET non-success status {status}"))),
                }
            }
            (None, Some(path)) => file(path.into()).await?,
            (None, None) => return Err("it has no file to import".to_owned()),
        };
        let mime = mime(&bytes).ok_or("its file is not an image or a video")?;
        let bytes = base64::engine::general_purpose::STANDARD.encode(&bytes);
        json!({ "bytes_b64": bytes, "original_filename": item.label, "mime": mime })
    };
    let path = format!("workspaces/{workspace}/loom/import");
    let sent = backend.reach(Method::POST, &path, IMPORT, |request| request.json(&body)).await;
    let (status, answer) = sent.map_err(failed(NOT_IMPORTED))?;
    if status == StatusCode::PAYLOAD_TOO_LARGE {
        return Err(TOO_LARGE.to_owned());
    }
    if held_by_atelier && status == StatusCode::NOT_FOUND {
        return Err("Atelier holds no copy of its file, only its checksum".to_owned());
    }
    let imported = accepted(&Method::POST, status, &answer).map_err(failed(NOT_IMPORTED))?;
    let block = text(&imported, "block_id").map_err(failed(NOT_IMPORTED))?.to_owned();
    if in_album.is_some() {
        return Ok(block);
    }
    let path = format!("atelier/intake/items/{}/loom-projection", part(&item.item_id));
    let link = json!({ "loom_block_id": block });
    let sent = backend.reach(Method::PUT, &path, QUICK, |request| request.json(&link)).await;
    let (status, _) = sent.map_err(failed(NOT_LINKED))?;
    let known_file = imported.get("dedup_hit").and_then(Value::as_bool) == Some(true);
    match status {
        _ if status.is_success() => Ok(block),
        StatusCode::CONFLICT if known_file => Ok(block),
        StatusCode::CONFLICT => {
            Err("Atelier already links it to another block; refresh the Atelier panel and place it again".to_owned())
        }
        _ => Err(failed(NOT_LINKED)(format!("PUT non-success status {status}"))),
    }
}
