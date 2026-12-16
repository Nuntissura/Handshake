//! Single-use authenticated delivery of reviewed browser selections to a Desktop project.
use axum::{
    extract::{DefaultBodyLimit, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Router,
};
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use chrono::{DateTime, Utc};
use ring::{
    aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM},
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    future::Future,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{net::TcpListener, sync::Mutex};
use url::Url;

const ROUTE: &str = "/companion/v1/desktop";
const TTL: Duration = Duration::from_secs(300);
pub const EXTENSION_ORIGIN: &str = "chrome-extension://dapmboljgfafikagcllpdpjejlaobedb";
const LIMIT: usize = 16_384;

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Destination {
    pub account: String,
    pub persona: String,
    pub project: String,
    pub name: String,
    pub instance: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    schema: String,
    receiver: String,
    id: String,
    kind: String,
    origin: String,
    path: Option<String>,
    captured_at: DateTime<Utc>,
    width: u32,
    height: u32,
    language: String,
    samples: Vec<Value>,
    responsive: Responsive,
    text: String,
    annotation: String,
    project: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Responsive {
    widths: Vec<u32>,
    #[serde(rename = "incomplete")]
    _incomplete: bool,
    #[serde(rename = "dark")]
    _dark: bool,
}

fn is_style_sample(sample: &serde_json::Map<String, Value>) -> bool {
    sample
        .get("selector")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty() && s.len() <= 256)
        && sample.iter().all(|(key, value)| {
            matches!(
                key.as_str(),
                "selector"
                    | "bounds"
                    | "parent"
                    | "role"
                    | "filter"
                    | "texture"
                    | "transition"
                    | "font"
                    | "size"
                    | "weight"
                    | "lineHeight"
                    | "color"
                    | "background"
                    | "padding"
                    | "radius"
                    | "layout"
                    | "direction"
                    | "justify"
                    | "columns"
                    | "align"
                    | "margin"
                    | "gap"
                    | "position"
                    | "dimensions"
                    | "duration"
                    | "easing"
                    | "opacity"
                    | "shadow"
                    | "gradient"
                    | "contrast"
                    | "note"
                    | "icon"
            ) && value.as_str().is_some_and(|v| !v.contains('\0'))
        })
}

#[derive(Clone, PartialEq, Eq)]
pub struct Operation {
    pub id: String,
    pub digest: String,
}
impl Operation {
    pub fn resource(&self) -> String {
        format!("KSRC-{}", self.id.replace('-', ""))
    }
    fn validate(&self) -> Result<(), Refusal> {
        let id = uuid::Uuid::parse_str(&self.id).map_err(|_| Refusal::Invalid)?;
        if id.is_nil()
            || id.to_string() != self.id
            || self.digest.len() != 64
            || !self
                .digest
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        {
            return Err(Refusal::Invalid);
        }
        Ok(())
    }
}

pub struct Capture {
    pub id: String,
    pub digest: String,
    pub raw: String,
    pub text: String,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, PartialEq, Eq, Copy, Clone)]
pub enum Refusal {
    Invalid,
    Changed,
    Expired,
    Used,
    Unavailable,
}

impl Refusal {
    fn status(self) -> &'static str {
        match self {
            Self::Invalid => "invalid",
            Self::Changed => "changed",
            Self::Expired => "expired",
            Self::Used => "used",
            Self::Unavailable => "unavailable",
        }
    }
}

impl Capture {
    pub fn parse(raw: String) -> Result<Self, Refusal> {
        if raw.len() > LIMIT {
            return Err(Refusal::Invalid);
        }
        let doc: Selection = serde_json::from_str(&raw).map_err(|_| Refusal::Invalid)?;
        let url = Url::parse(&doc.origin).map_err(|_| Refusal::Invalid)?;
        let sample = doc
            .samples
            .first()
            .and_then(Value::as_object)
            .ok_or(Refusal::Invalid)?;
        let uuid = uuid::Uuid::parse_str(&doc.id).map_err(|_| Refusal::Invalid)?;
        if doc.schema != "handshake.capture.v1"
            || doc.receiver != "desktop"
            || doc.kind != "selection"
            || doc.id != uuid.to_string()
            || uuid.is_nil()
            || !matches!(url.scheme(), "http" | "https")
            || url.origin().ascii_serialization() != doc.origin
            || doc.path.as_ref().is_some_and(|p| {
                !p.starts_with('/')
                    || p.starts_with("//")
                    || p.contains(['?', '#', '\\'])
                    || p.chars().any(char::is_control)
            })
            || doc.width == 0
            || doc.height == 0
            || doc.language.encode_utf16().count() > 35
            || doc.samples.len() != 1
            || !is_style_sample(sample)
            || doc.responsive.widths.len() > 16
            || doc
                .responsive
                .widths
                .iter()
                .any(|w| !(1..=32768).contains(w))
            || doc.responsive.widths.windows(2).any(|x| x[0] >= x[1])
            || doc.text.contains('\0')
            || doc.language.contains('\0')
            || doc.text.is_empty()
            || doc.text.trim() != doc.text
            || doc.text.encode_utf16().count() > 2000
            || doc.annotation.contains('\0')
            || doc.project.as_ref().is_some_and(|p| p.contains('\0'))
        {
            return Err(Refusal::Invalid);
        }
        let expires_at = doc
            .captured_at
            .checked_add_signed(chrono::Duration::seconds(300))
            .ok_or(Refusal::Expired)?;
        if doc.captured_at > Utc::now() + chrono::Duration::seconds(5) || expires_at <= Utc::now() {
            return Err(Refusal::Expired);
        }
        Ok(Self {
            id: doc.id,
            digest: hex::encode(Sha256::digest(raw.as_bytes())),
            raw,
            text: doc.text,
            expires_at,
        })
    }
}

/// Each call reauthorizes the original native session and reads through its record-user scope.
pub trait Receiver: Send + Sync + 'static {
    fn destination(&self) -> impl Future<Output = Result<Destination, Refusal>> + Send;
    fn lookup(
        &self,
        capture: &Operation,
    ) -> impl Future<Output = Result<Option<String>, Refusal>> + Send;
    fn save(
        &self,
        capture: &Capture,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> impl Future<Output = Result<(), Refusal>> + Send;
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    receiver: String,
    action: String,
    destination: Option<Destination>,
    raw: Option<String>,
    capture: Option<String>,
    sha256: Option<String>,
}

struct Channel<R> {
    receiver: R,
    destination: Destination,
    origin: String,
    host: String,
    key: LessSafeKey,
    expires: Instant,
    approved: Mutex<Option<Operation>>,
}

// Keep no text, pairing key or session token. A new pairing must wait for an
// already submitted write or honour a cancellation for the entire replay window.
struct Settlement {
    expires: Instant,
    digest: String,
    cancelled: std::sync::atomic::AtomicBool,
    transaction: Mutex<()>,
}

fn settlement(destination: &Destination, op: &Operation) -> Result<Arc<Settlement>, Refusal> {
    use std::{
        collections::HashMap,
        sync::{Mutex, OnceLock},
    };
    static LIVE: OnceLock<Mutex<HashMap<[u8; 32], Arc<Settlement>>>> = OnceLock::new();
    let key: [u8; 32] =
        Sha256::digest(serde_json::to_vec(&(destination, &op.id)).map_err(|_| Refusal::Invalid)?)
            .into();
    let now = Instant::now();
    let mut live = LIVE
        .get_or_init(Default::default)
        .lock()
        .map_err(|_| Refusal::Unavailable)?;
    live.retain(|_, s| now < s.expires || Arc::strong_count(s) > 1);
    if live.len() >= 4096 && !live.contains_key(&key) {
        return Err(Refusal::Unavailable);
    }
    let gate = live.entry(key).or_insert_with(|| {
        Arc::new(Settlement {
            expires: now + TTL + Duration::from_secs(5),
            digest: op.digest.clone(),
            cancelled: Default::default(),
            transaction: Default::default(),
        })
    });
    if gate.digest != op.digest {
        return Err(Refusal::Used);
    }
    Ok(gate.clone())
}

impl<R: Receiver> Channel<R> {
    async fn dispatch_owned(
        self: Arc<Self>,
        request: Request,
        budget: Duration,
    ) -> Result<Value, Refusal> {
        // A disconnected browser drops the response, never the submitted
        // transaction or its per-operation fence.
        let worker = tokio::spawn(async move { self.dispatch(request).await });
        match tokio::time::timeout(budget, worker).await {
            Ok(Ok(outcome)) => outcome,
            _ => Err(Refusal::Unavailable),
        }
    }

    async fn dispatch(&self, request: Request) -> Result<Value, Refusal> {
        use std::sync::atomic::Ordering;
        if Instant::now() >= self.expires {
            return Err(Refusal::Expired);
        }
        if request.receiver != "desktop" {
            return Err(Refusal::Invalid);
        }
        if self.receiver.destination().await? != self.destination {
            return Err(Refusal::Changed);
        }
        if request.action == "discover"
            && request.destination.is_none()
            && request.raw.is_none()
            && request.capture.is_none()
            && request.sha256.is_none()
        {
            return Ok(
                json!({"status":"ready","destination":self.destination,"version":1,
                "kinds":["selection"],"max_bytes":LIMIT}),
            );
        }
        if request.destination.as_ref() != Some(&self.destination) {
            return Err(Refusal::Changed);
        }
        let action = request.action.as_str();
        let (op, body) = match (action, request.capture, request.sha256, request.raw) {
            ("send" | "status", None, None, Some(raw)) => {
                let capture = Capture::parse(raw)?;
                (
                    Operation {
                        id: capture.id.clone(),
                        digest: capture.digest.clone(),
                    },
                    Some(capture),
                )
            }
            ("cancel" | "status", Some(id), Some(digest), None) => (Operation { id, digest }, None),
            _ => return Err(Refusal::Invalid),
        };
        op.validate()?;
        let settlement = settlement(&self.destination, &op)?;
        {
            let mut approved = self.approved.lock().await;
            if approved.as_ref().is_some_and(|seen| seen != &op) {
                return Err(Refusal::Used);
            }
            if action != "status" {
                *approved = Some(op.clone());
            }
            if action == "cancel" {
                settlement.cancelled.store(true, Ordering::Release);
            }
        }
        // Cancellation signals a waiting commit before waiting for its durable outcome.
        let _transaction = settlement.transaction.lock().await;
        if Instant::now() >= self.expires {
            return Err(Refusal::Expired);
        }
        let response = |status: &str| json!({"status":status,"destination":self.destination,"capture":op.id,"sha256":op.digest});
        let receipt = match self.receiver.lookup(&op).await? {
            Some(receipt) => receipt,
            None if settlement.cancelled.load(Ordering::Acquire) => {
                return Ok(response("cancelled"))
            }
            None if action == "status" => return Ok(response("absent")),
            None => {
                let capture = body.ok_or(Refusal::Invalid)?;
                if Instant::now() >= self.expires || Utc::now() >= capture.expires_at {
                    return Err(Refusal::Expired);
                }
                let result = self.receiver.save(&capture, &settlement.cancelled).await;
                match self.receiver.lookup(&op).await? {
                    Some(receipt) => receipt,
                    None if settlement.cancelled.load(Ordering::Acquire) => {
                        return Ok(response("cancelled"))
                    }
                    None => return Err(result.err().unwrap_or(Refusal::Unavailable)),
                }
            }
        };
        let mut approved = self.approved.lock().await;
        if approved.as_ref().is_some_and(|seen| seen != &op) {
            return Err(Refusal::Used);
        }
        *approved = Some(op.clone());
        drop(approved);
        if self.receiver.destination().await? != self.destination {
            return Err(Refusal::Changed);
        }
        if receipt.is_empty() {
            return Err(Refusal::Unavailable);
        }
        Ok(
            json!({"status":"verified","capture":op.id,"project":self.destination.project,
            "receipt":receipt,"sha256":op.digest,"destination":self.destination,
            "resource":op.resource(),"revision":1}),
        )
    }
}

fn random<const N: usize>() -> Result<[u8; N], Refusal> {
    let mut bytes = [0u8; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| Refusal::Unavailable)?;
    Ok(bytes)
}

async fn endpoint<R: Receiver>(
    State(channel): State<Arc<Channel<R>>>,
    headers: HeaderMap,
    body: String,
) -> Result<Response, StatusCode> {
    if headers.get(header::HOST).and_then(|h| h.to_str().ok()) != Some(channel.host.as_str())
        || headers.get(header::ORIGIN).and_then(|h| h.to_str().ok())
            != Some(channel.origin.as_str())
        || headers.contains_key(header::COOKIE)
        || headers.contains_key(header::AUTHORIZATION)
    {
        return Err(StatusCode::FORBIDDEN);
    }
    let mut bytes = STANDARD.decode(body).map_err(|_| StatusCode::BAD_REQUEST)?;
    if bytes.len() < 28 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let (nonce, cipher) = bytes.split_at_mut(12);
    let nonce: [u8; 12] = nonce.try_into().map_err(|_| StatusCode::BAD_REQUEST)?;
    let prefix = format!("{}{ROUTE}", channel.origin);
    let plain = channel
        .key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(format!("{prefix}/request").as_bytes()),
            cipher,
        )
        .map_err(|_| StatusCode::FORBIDDEN)?;
    let answer = match serde_json::from_slice::<Request>(plain) {
        Ok(request) => {
            channel
                .clone()
                .dispatch_owned(request, Duration::from_secs(20))
                .await
        }
        Err(_) => Err(Refusal::Invalid),
    }
    .unwrap_or_else(|e| json!({"status":e.status()}));
    let mut reply = answer.to_string().into_bytes();
    let iv = random::<12>().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut aad = format!("{prefix}/response/").into_bytes();
    aad.extend_from_slice(&nonce);
    channel
        .key
        .seal_in_place_append_tag(Nonce::assume_unique_for_key(iv), Aad::from(aad), &mut reply)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let response = STANDARD.encode([iv.as_slice(), &reply].concat());
    Ok((
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, channel.origin.as_str()),
        ],
        response,
    )
        .into_response())
}

pub async fn pair(receiver: impl Receiver) -> Result<String, Refusal> {
    let destination = receiver.destination().await?;
    if [
        &destination.instance,
        &destination.account,
        &destination.persona,
        &destination.project,
        &destination.name,
    ]
    .iter()
    .any(|field| field.trim().is_empty())
    {
        return Err(Refusal::Invalid);
    }
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|_| Refusal::Unavailable)?;
    let addr = listener.local_addr().map_err(|_| Refusal::Unavailable)?;
    let secret = random::<32>()?;
    let key =
        LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &secret).map_err(|_| Refusal::Unavailable)?);
    let channel = Arc::new(Channel {
        receiver,
        destination,
        key,
        expires: Instant::now() + TTL,
        host: addr.to_string(),
        origin: EXTENSION_ORIGIN.into(),
        approved: Mutex::new(None),
    });
    let router = Router::new()
        .route(ROUTE, post(endpoint))
        .layer(DefaultBodyLimit::max(65_536))
        .with_state(channel);
    tokio::spawn(async move {
        let _ = tokio::time::timeout(TTL, async move { axum::serve(listener, router).await }).await;
    });
    Ok(format!(
        "{}.{}",
        addr.port(),
        URL_SAFE_NO_PAD.encode(secret)
    ))
}

#[cfg(test)]
mod tests;
