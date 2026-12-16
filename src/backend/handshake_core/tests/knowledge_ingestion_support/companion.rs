//! Authenticated loopback transfer into a real isolated Desktop store.
use super::*;
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use handshake_companion::EXTENSION_ORIGIN;
use handshake_core::knowledge_ingestion::engine::IngestionEngine;
use handshake_core::storage::knowledge::KnowledgeStore;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use ring::rand::{SecureRandom, SystemRandom};
use sha2::{Digest, Sha256};

/// Private stdin/stdout fixture for a separate, headless Chrome process. No session credentials
/// or reviewed content leave the test store through this pipe.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "requires an attached companion browser over private pipes"]
async fn companion_browser_pipe() {
    use std::io::{BufRead, Write};
    let mode = std::env::var("HANDSHAKE_COMPANION_TEST_PIPE").expect("explicit test mode");
    assert!(matches!(mode.as_str(), "cancel" | "loss" | "offline"));
    let expected = usize::from(mode != "cancel");
    let env = open_embedded_ingestion_fixture()
        .await
        .expect("isolated store");
    let account = AccountFixture::install(&env.store.storage).await;
    let state = app_state_for(&env.store).await;
    let workspace_id = account.create_workspace(&state).await;
    let (base, server) = start_server(state).await;
    let http = account.client();
    let target = json!({"workspace_id":workspace_id,"approve_external_import":true,"pairing":Uuid::now_v7()});
    let input = std::io::stdin();
    let mut lines = input.lock().lines();
    assert_eq!(lines.next().unwrap().unwrap(), "begin");
    let paired = http
        .post(format!("{base}/companion/pair"))
        .json(&target)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let root = paired["root_id"].as_str().unwrap();
    println!(
        "HSK-COMPANION {}",
        json!({"code":paired["code"],"destination":paired["destination"]})
    );
    std::io::stdout().flush().unwrap();
    let mut accepted = None;
    for cmd in lines {
        assert_eq!(cmd.unwrap(), "inspect");
        let rows = http
            .get(format!("{base}/knowledge/ingestion/roots/{root}/sources"))
            .query(&[("workspace_id", &workspace_id)])
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        let sources = rows["sources"].as_array().unwrap();
        assert!(sources.len() <= 1);
        let mut reply = json!({"count":sources.len()});
        if let Some(row) = sources.first() {
            let receipt = http
                .post(format!("{base}/companion/operation"))
                .json(&target)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json::<Value>()
                .await
                .unwrap();
            assert_eq!(row["provenance"]["receipt"], receipt["receipt"]);
            assert_eq!(row["provenance"]["pairing"], target["pairing"]);
            reply["project"] = json!(workspace_id);
            reply["capture"] = row["provenance"]["capture"].clone();
            reply["sha256"] = row["content_hash"].clone();
            reply["receipt"] = receipt["receipt"].clone();
            accepted = Some(reply.clone());
        }
        println!("HSK-COMPANION {}", reply);
        std::io::stdout().flush().unwrap();
    }
    server.abort();
    env.store.shutdown().await.unwrap();
    let reopened = Arc::new(env.store.reopen_database().await.unwrap());
    let engine = IngestionEngine::from_database(reopened.clone());
    let sources = reopened
        .list_knowledge_sources_for_root(root)
        .await
        .unwrap();
    assert_eq!(sources.len(), expected);
    if expected == 1 {
        let prior = accepted.expect("browser requested authorized readback");
        let source = &sources[0];
        assert_eq!(source.workspace_id, workspace_id);
        assert_eq!(source.provenance["capture"], prior["capture"]);
        assert_eq!(source.provenance["receipt"], prior["receipt"]);
        let raw = source.provenance["raw"].as_str().unwrap();
        assert_eq!(hex::encode(Sha256::digest(raw.as_bytes())), prior["sha256"]);
        let spans = engine
            .store()
            .list_source_spans(&source.source_id)
            .await
            .unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].content, "Café sample");
        assert_eq!(spans[0].receipt_id, prior["receipt"]);
        let receipt = engine
            .store()
            .get_extraction_receipt(&spans[0].receipt_id)
            .await
            .unwrap()
            .unwrap();
        let events = reopened
            .storage()
            .list_account_kernel_events_for_aggregate(
                &account.session_token,
                &hex::encode(Sha256::digest(account.binding_token().as_bytes())),
                "knowledge_ingestion_receipt",
                &source.source_id,
            )
            .await
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_id, receipt.receipt_event_id.unwrap());
    }
    reopened.storage().shutdown().await.unwrap();
}

async fn send(code: &str, request: Value) -> Value {
    let (port, key) = code.split_once('.').unwrap();
    let route = "/companion/v1/desktop";
    let key = LessSafeKey::new(
        UnboundKey::new(&AES_256_GCM, &URL_SAFE_NO_PAD.decode(key).unwrap()).unwrap(),
    );
    let prefix = format!("{EXTENSION_ORIGIN}{route}");
    let mut iv = [0u8; 12];
    SystemRandom::new().fill(&mut iv).unwrap();
    let mut data = request.to_string().into_bytes();
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(iv),
        Aad::from(format!("{prefix}/request").as_bytes()),
        &mut data,
    )
    .unwrap();
    let reply = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .post(format!("http://127.0.0.1:{port}{route}"))
        .header("origin", EXTENSION_ORIGIN)
        .body(STANDARD.encode([iv.as_slice(), &data].concat()))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    let mut decoded = STANDARD.decode(reply).unwrap();
    let (nonce, cipher) = decoded.split_at_mut(12);
    let mut aad = format!("{prefix}/response/").into_bytes();
    aad.extend_from_slice(&iv);
    let plain = key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce.try_into().unwrap()),
            Aad::from(aad),
            cipher,
        )
        .unwrap();
    serde_json::from_slice(plain).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn companion_authenticated_import_has_one_durable_receipt() {
    let env = open_embedded_ingestion_fixture()
        .await
        .expect("isolated store");
    let account = AccountFixture::install(&env.store.storage).await;
    let state = app_state_for(&env.store).await;
    let workspace_id = account.create_workspace(&state).await;
    let (base, server) = start_server(state).await;
    let http = account.client();
    let target = json!({"workspace_id":workspace_id,"approve_external_import":true,"pairing":Uuid::now_v7()});
    let url = format!("{base}/companion/pair");
    assert_eq!(
        reqwest::Client::new()
            .post(&url)
            .json(&target)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    let foreign = account_session_support::OwnerSession::provision(
        &env.store.storage,
        account.binding_token(),
    )
    .await;
    assert_eq!(
        foreign
            .client()
            .post(&url)
            .json(&target)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    let paired = http
        .post(&url)
        .json(&target)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let root = paired["root_id"].as_str().unwrap();
    let code = paired["code"].as_str().unwrap();
    let discovery = send(code, json!({"action":"discover","receiver":"desktop"})).await;
    assert_eq!(discovery["status"], "ready");
    assert_eq!(discovery["destination"]["project"], workspace_id);
    assert_eq!(discovery["destination"]["account"], account.account_id);
    let capture = Uuid::now_v7().to_string();
    let raw=json!({"schema":"handshake.capture.v1","id":capture,"kind":"selection",
        "origin":"https://sample.test","captured_at":chrono::Utc::now(),"width":960,"height":650,
        "language":"en","path":"/preview","samples":[{"selector":"span","dimensions":"auto × auto"}],
        "responsive":{"widths":[500,1000],"incomplete":false,"dark":false},"text":"Café","receiver":"desktop",
        "annotation":"Heading","project":"Different display hint"}).to_string();
    let digest = hex::encode(Sha256::digest(raw.as_bytes()));
    let mut request = json!({"action":"status","receiver":"desktop","destination":discovery["destination"],"raw":raw});
    assert_eq!(send(code, request.clone()).await["status"], "absent");
    request["action"] = json!("send");
    let (one, two) = tokio::join!(send(code, request.clone()), send(code, request.clone()));
    assert_eq!(one["status"], "verified");
    assert_eq!(two, one);
    assert_eq!(one["capture"], capture);
    assert_eq!(one["sha256"], digest);
    assert_eq!(one["project"], workspace_id);
    assert_eq!(one["destination"], discovery["destination"]);
    assert_eq!(
        one["resource"],
        format!("KSRC-{}", capture.replace('-', ""))
    );
    assert_eq!(one["revision"], 1);
    let identity = json!({"action":"status","receiver":"desktop","destination":discovery["destination"],"capture":capture,"sha256":digest});
    assert_eq!(send(code, identity.clone()).await, one);
    let receipt_id = one["receipt"].as_str().unwrap();
    request["raw"] = json!(format!("{raw} "));
    assert_eq!(send(code, request.clone()).await["status"], "used");
    let first_target = target;
    let target = json!({"workspace_id":workspace_id,"approve_external_import":true,"pairing":Uuid::now_v7()});
    let pair_again = http
        .post(&url)
        .json(&target)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let again = pair_again["code"].as_str().unwrap();
    assert_eq!(
        http.post(format!("{base}/companion/revoke"))
            .json(&first_target)
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    assert_eq!(
        http.post(&url)
            .json(&first_target)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(send(code, request.clone()).await["status"], "changed");
    assert_eq!(send(again, identity.clone()).await, one);
    assert_eq!(send(again, request.clone()).await["status"], "used");
    let mut cancel = identity;
    cancel["action"] = json!("cancel");
    assert_eq!(send(again, cancel).await, one);
    assert_eq!(
        http.post(format!("{base}/companion/revoke"))
            .json(&target)
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    assert_eq!(send(again, request).await["status"], "changed");
    server.abort();
    env.store.shutdown().await.unwrap();
    let reopened = Arc::new(env.store.reopen_database().await.unwrap());
    let engine = IngestionEngine::from_database(reopened.clone());
    let sources = reopened
        .list_knowledge_sources_for_root(root)
        .await
        .unwrap();
    assert_eq!(sources.len(), 1);
    let source = &sources[0];
    assert_eq!(source.workspace_id, workspace_id);
    assert_eq!(source.content_hash, digest);
    assert_eq!(source.provenance["raw"], raw);
    assert_eq!(source.provenance["capture"], capture);
    assert_eq!(source.provenance["pairing"], first_target["pairing"]);
    let spans = engine
        .store()
        .list_source_spans(&source.source_id)
        .await
        .unwrap();
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].content, "Café");
    assert_eq!(spans[0].receipt_id, receipt_id);
    let receipt = engine
        .store()
        .get_extraction_receipt(receipt_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(receipt.content_hash, digest);
    assert_eq!(receipt.receipt_event_id, source.last_index_receipt_event_id);
    let events = reopened
        .storage()
        .list_account_kernel_events_for_aggregate(
            &account.session_token,
            &hex::encode(Sha256::digest(account.binding_token().as_bytes())),
            "knowledge_ingestion_receipt",
            &source.source_id,
        )
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event_id, receipt.receipt_event_id.unwrap());
    reopened.storage().shutdown().await.unwrap();
}
