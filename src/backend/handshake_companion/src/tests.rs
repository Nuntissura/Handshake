use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

fn fixture() -> Value {
    json!({"schema":"handshake.capture.v1","id":"47c43cd6-2f47-4247-b237-49a92163eb6e","kind":"selection",
        "origin":"https://sample.test","captured_at":Utc::now(),"width":960,"height":650,"language":"en",
        "path":"/preview","samples":[{"selector":"span","dimensions":"auto × auto"}],
        "responsive":{"widths":[500,1000],"incomplete":false,"dark":false},"text":"Café","receiver":"desktop",
        "annotation":"Heading","project":"Design"})
}

#[test]
fn utf8_boundary_and_exact_payload() {
    let mut doc = fixture();
    let raw = doc.to_string();
    let capture = Capture::parse(raw.clone()).unwrap();
    assert_eq!(capture.raw, raw);
    assert_eq!(capture.text, "Café");
    assert_eq!(capture.digest, hex::encode(Sha256::digest(raw.as_bytes())));
    doc.as_object_mut().unwrap().remove("project");
    let padding = LIMIT - doc.to_string().len();
    doc["annotation"] = json!(format!("Heading{}", "a".repeat(padding)));
    assert_eq!(doc.to_string().len(), LIMIT);
    assert!(Capture::parse(doc.to_string()).is_ok());
    assert_eq!(
        Capture::parse(format!("{} ", doc)).err(),
        Some(Refusal::Invalid)
    );
}

#[test]
fn refuse_out_of_scope_captures() {
    for patch in [
        json!({"origin":"https://user:pass@example.org"}),
        json!({"origin":"https://example.org?q"}),
        json!({"kind":"page"}),
        json!({"path":"//remote"}),
        json!({"path":"/private#token"}),
        json!({"path":"/?secret"}),
        json!({"text":" Café "}),
        json!({"text":""}),
        json!({"samples":[{"selector":"div","frame":"image"}]}),
        json!({"thumbnail":"data:image/png;base64,xxx"}),
        json!({"samples":[{"selector":"span"},{"selector":"div"}]}),
        json!({"receiver":"portal"}),
        json!({"responsive":{"incomplete":false,"widths":[400,400],"dark":true}}),
        json!({"id":"not-uuid"}),
    ] {
        let mut doc = fixture();
        doc.as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        assert_eq!(
            Capture::parse(doc.to_string()).err(),
            Some(Refusal::Invalid)
        );
    }
    let mut doc = fixture();
    doc["captured_at"] = json!(Utc::now() - chrono::Duration::seconds(301));
    assert_eq!(
        Capture::parse(doc.to_string()).err(),
        Some(Refusal::Expired)
    );
}

#[derive(Default)]
struct Controlled {
    revoked: AtomicBool,
    writes: Arc<Mutex<Vec<String>>>,
    settle: Option<Arc<tokio::sync::Notify>>,
    fail_readback: AtomicBool,
}
impl Receiver for Controlled {
    async fn destination(&self) -> Result<Destination, Refusal> {
        if self.revoked.load(Ordering::Acquire) {
            return Err(Refusal::Changed);
        }
        Ok(Destination {
            account: "account".into(),
            persona: "profile".into(),
            instance: "store".into(),
            project: "project".into(),
            name: "Name".into(),
        })
    }
    async fn lookup(&self, c: &Operation) -> Result<Option<String>, Refusal> {
        let writes = self.writes.lock().await;
        if writes.is_empty() {
            return Ok(None);
        }
        if self.fail_readback.swap(false, Ordering::AcqRel) {
            return Err(Refusal::Unavailable);
        }
        if writes[0] != c.digest {
            return Err(Refusal::Used);
        }
        Ok(Some("receipt".into()))
    }
    async fn save(&self, c: &Capture, _: &std::sync::atomic::AtomicBool) -> Result<(), Refusal> {
        if let Some(gate) = &self.settle {
            gate.notified().await;
        }
        self.writes.lock().await.push(c.digest.clone());
        Ok(())
    }
}
#[tokio::test]
async fn timeout_does_not_confirm_absence_or_cancel_a_submitted_write() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let writes = Arc::new(Mutex::new(Vec::new()));
    let target = Controlled::default().destination().await.unwrap();
    let pair = || {
        Arc::new(Channel {
            receiver: Controlled {
                writes: writes.clone(),
                settle: Some(gate.clone()),
                ..Default::default()
            },
            destination: target.clone(),
            origin: EXTENSION_ORIGIN.into(),
            host: "127.0.0.1:8080".into(),
            key: LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &random::<32>().unwrap()).unwrap()),
            expires: Instant::now() + TTL,
            approved: Mutex::new(None),
        })
    };
    let mut doc = fixture();
    doc["id"] = json!("47c43cd6-2f47-4247-b237-49a92163eb63");
    let capture = Capture::parse(doc.to_string()).unwrap();
    let send = serde_json::from_value(
        json!({"action":"send","receiver":"desktop","destination":target,"raw":capture.raw}),
    )
    .unwrap();
    let query = |action: &str| {
        serde_json::from_value(json!({"action":action,"receiver":"desktop","destination":target,"capture":capture.id,"sha256":capture.digest})).unwrap()
    };
    let budget = Duration::from_millis(15);
    assert_eq!(
        pair().dispatch_owned(send, budget).await,
        Err(Refusal::Unavailable)
    );
    let retry = pair();
    let mut status = Box::pin(retry.dispatch(query("status")));
    let mut cancel = Box::pin(retry.dispatch(query("cancel")));
    assert!(tokio::time::timeout(budget, &mut status).await.is_err());
    assert!(tokio::time::timeout(budget, &mut cancel).await.is_err());
    gate.notify_one();
    let (a, b) = tokio::join!(status, cancel);
    assert_eq!(a, b);
    assert_eq!(a.unwrap()["status"], "verified");
    assert_eq!(writes.lock().await.len(), 1);
}

#[tokio::test]
async fn canonical_readback_after_loss_and_concurrent_retry() {
    let receiver = Controlled::default();
    let target = receiver.destination().await.unwrap();
    let raw = fixture().to_string();
    let mut channel = Channel {
        receiver,
        destination: target.clone(),
        origin: EXTENSION_ORIGIN.into(),
        host: "127.0.0.1:8080".into(),
        key: LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &random::<32>().unwrap()).unwrap()),
        expires: Instant::now() + TTL,
        approved: Mutex::new(None),
    };
    let request = || Request {
        receiver: "desktop".into(),
        action: "send".into(),
        destination: Some(target.clone()),
        raw: Some(raw.clone()),
        capture: None,
        sha256: None,
    };
    let mut changed = request();
    changed.destination.as_mut().unwrap().name = "other".into();
    assert_eq!(channel.dispatch(changed).await, Err(Refusal::Changed));
    let mut changed = request();
    changed.destination.as_mut().unwrap().instance = "other".into();
    assert_eq!(channel.dispatch(changed).await, Err(Refusal::Changed));
    let mut status = request();
    status.action = "status".into();
    let capture = Capture::parse(raw.clone()).unwrap();
    assert_eq!(
        channel.dispatch(status).await.unwrap(),
        json!({
            "status":"absent","destination":target,"capture":capture.id,"sha256":capture.digest
        })
    );
    channel
        .receiver
        .fail_readback
        .store(true, Ordering::Release);
    assert_eq!(channel.dispatch(request()).await, Err(Refusal::Unavailable));
    let (a, b) = tokio::join!(channel.dispatch(request()), channel.dispatch(request()));
    assert_eq!(a, b);
    let committed = a.unwrap();
    assert_eq!(committed["receipt"], "receipt");
    assert_eq!(
        committed["resource"],
        format!("KSRC-{}", capture.id.replace('-', ""))
    );
    assert_eq!(committed["revision"], 1);
    let identity = |action: &str| Request {
        action: action.to_string(),
        capture: Some(capture.id.clone()),
        sha256: Some(capture.digest.clone()),
        raw: None,
        ..request()
    };
    assert_eq!(
        channel.dispatch(identity("status")).await.unwrap(),
        committed
    );
    assert_eq!(
        channel.dispatch(identity("cancel")).await.unwrap(),
        committed
    );
    let mut changed = request();
    changed.raw = Some(format!("{raw} "));
    assert_eq!(channel.dispatch(changed).await, Err(Refusal::Used));
    channel.receiver.revoked.store(true, Ordering::Release);
    assert_eq!(channel.dispatch(request()).await, Err(Refusal::Changed));
    channel.expires = Instant::now();
    assert_eq!(channel.dispatch(request()).await, Err(Refusal::Expired));
    assert_eq!(channel.receiver.writes.lock().await.len(), 1);
}

#[tokio::test]
async fn cancel_binds_to_the_approved_operation_before_commit() {
    let receiver = Controlled::default();
    let target = receiver.destination().await.unwrap();
    let mut doc = fixture();
    doc["id"] = json!("47c43cd6-2f47-4247-b237-49a92163eb62");
    let capture = Capture::parse(doc.to_string()).unwrap();
    let mut channel = Channel {
        receiver,
        destination: target.clone(),
        origin: EXTENSION_ORIGIN.into(),
        host: "127.0.0.1:8080".into(),
        key: LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &random::<32>().unwrap()).unwrap()),
        expires: Instant::now() + TTL,
        approved: Mutex::new(None),
    };
    let expected = json!({"status":"cancelled","capture":capture.id,"sha256":capture.digest,"destination":target});
    for action in ["cancel", "status", "send"] {
        channel.approved = Mutex::new(None);
        channel.key =
            LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &random::<32>().unwrap()).unwrap());
        let request = if action == "send" {
            json!({"action":action,"receiver":"desktop","destination":target,"raw":capture.raw})
        } else {
            json!({"action":action,"receiver":"desktop","destination":target,"capture":capture.id,"sha256":capture.digest})
        };
        assert_eq!(
            channel
                .dispatch(serde_json::from_value(request).unwrap())
                .await
                .unwrap(),
            expected
        );
    }
    assert!(channel.receiver.writes.lock().await.is_empty());
}

#[tokio::test]
async fn unpaired_origins_and_corrupt_ciphertext_rejected() {
    let code = pair(Controlled::default()).await.unwrap();
    let port = code.split_once('.').unwrap().0;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for origin in ["https://sample.test", EXTENSION_ORIGIN] {
        let resp = client
            .post(format!("http://127.0.0.1:{port}{ROUTE}"))
            .header(header::ORIGIN, origin)
            .body(STANDARD.encode([0u8; 32]))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }
}
