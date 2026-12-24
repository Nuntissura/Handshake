//! WP-KERNEL-009 CRDTAndConcurrencyCore bridge + API tests.
//!
//! Modules map 1:1 to microtasks:
//!   - mt_067_yjs_bridge: MT-067 TiptapYjsBridgeContract
//!   - mt_075_conflict_ui: MT-075 ConflictUiStateModel
//!
//! The HTTP tests serve the REAL axum router over a loopback TcpListener and
//! drive it with reqwest — in-process Handshake backend, real embedded storage,
//! no external relay (the MT-078 posture this surface must keep).

#[allow(dead_code)]
mod user_manual_support;

// WP-KERNEL-012 MT-109 / LM-RLS-002: the HTTP proofs run as an authenticated record user
// (persisted account session + live native-MCP channel binding) in an Owner-created workspace.
#[path = "account_session_support/mod.rs"]
mod account_session_support;

use account_session_support::{AccountFixture, OwnerSession};
use base64::Engine;
use handshake_core::kernel::crdt::actor_site::{
    derive_knowledge_site_id, KnowledgeActorIdV1, KnowledgeActorKind,
};
use handshake_core::kernel::crdt::persistence::sha256_hex;
use handshake_core::kernel::crdt::state_vector::KnowledgeStateVectorV1;
use handshake_core::kernel::crdt::yjs_bridge::{
    YjsUpdateEnvelopeV1, YJS_UPDATE_ENCODING_V1, YJS_UPDATE_ENVELOPE_SCHEMA_ID,
};
use handshake_core::storage::surreal::SurrealDatabase;
use handshake_core::storage::tests::{embedded_test_backend, EmbeddedTestBackend};
use handshake_core::storage::StorageError;
use yrs::updates::decoder::Decode;
use yrs::{Doc, ReadTxn, Text, Transact, Update};

async fn embedded_backend_or_blocked() -> EmbeddedTestBackend {
    match embedded_test_backend().await {
        Ok(backend) => backend,
        Err(err) => panic!("failed to init embedded backend: {err:?}"),
    }
}

/// Serve the knowledge CRDT router (plus the RichDocument routes that create the documents the
/// CRDT draft log belongs to) on a loopback port; returns the base url. MT-154: every CRDT route
/// authorizes the exact RichDocument and its workspace for the calling account session.
async fn serve_knowledge_crdt(backend: &EmbeddedTestBackend) -> String {
    let state =
        user_manual_support::app_state_for(&SurrealDatabase::new(backend.storage.clone())).await;
    let app = handshake_core::api::knowledge_crdt::routes(state.clone())
        .merge(handshake_core::api::knowledge_documents::routes(state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve router");
    });
    format!("http://{addr}")
}

/// A workspace created through the real `POST /workspaces` route as `owner`.
async fn owned_workspace(backend: &EmbeddedTestBackend, owner: &OwnerSession) -> String {
    let db = SurrealDatabase::new(backend.storage.clone());
    owner
        .create_workspace(&user_manual_support::app_state_for(&db).await)
        .await
}

/// A RichDocument the account owns in `workspace_id`, created through POST /knowledge/documents.
async fn owned_document(
    base_url: &str,
    client: &reqwest::Client,
    workspace_id: &str,
    label: &str,
) -> String {
    let response = client
        .post(format!("{base_url}/knowledge/documents"))
        .header("x-hsk-actor-id", format!("crdt-{label}"))
        .header("x-hsk-kernel-task-run-id", format!("KTR-CRDT-{label}"))
        .header("x-hsk-session-run-id", format!("SR-CRDT-{label}"))
        .header("x-hsk-actor-kind", "operator")
        .json(&serde_json::json!({
            "workspace_id": workspace_id,
            "title": format!("crdt {label}"),
            "content_json": {
                "type": "doc",
                "content": [{ "type": "paragraph", "content": [{ "type": "text", "text": "body" }] }]
            }
        }))
        .send()
        .await
        .expect("create rich document");
    let status = response.status();
    let body: serde_json::Value = response.json().await.expect("create document body");
    assert_eq!(
        status,
        reqwest::StatusCode::OK,
        "owner document create: {body}"
    );
    body["document"]["rich_document_id"]
        .as_str()
        .expect("created rich document id")
        .to_owned()
}

/// The first content of the Yjs client `client_id`, as an editor sends it.
fn yjs_text_update(client_id: u32, payload: &[u8]) -> Vec<u8> {
    let document = Doc::with_client_id(u64::from(client_id));
    let body = document.get_or_insert_text("body");
    let before = document.transact().state_vector();
    body.push(
        &mut document.transact_mut(),
        String::from_utf8_lossy(payload).as_ref(),
    );
    let encoded = document.transact().encode_diff_v1(&before);
    encoded
}

#[allow(clippy::too_many_arguments)]
fn envelope(
    workspace_id: &str,
    document_id: &str,
    crdt_document_id: &str,
    update_id: &str,
    actor: &KnowledgeActorIdV1,
    session_id: &str,
    bytes: &[u8],
    before: &KnowledgeStateVectorV1,
    after: &KnowledgeStateVectorV1,
) -> YjsUpdateEnvelopeV1 {
    let site = derive_knowledge_site_id(workspace_id, crdt_document_id, actor);
    let update = yjs_text_update(site.yjs_client_id, bytes);
    YjsUpdateEnvelopeV1 {
        schema_id: YJS_UPDATE_ENVELOPE_SCHEMA_ID.to_string(),
        workspace_id: workspace_id.to_string(),
        document_id: document_id.to_string(),
        crdt_document_id: crdt_document_id.to_string(),
        update_id: update_id.to_string(),
        actor_id: actor.canonical(),
        site_id: site.site_id,
        session_id: session_id.to_string(),
        trace_id: format!("trace-{update_id}"),
        document_schema_id: "hsk.doc.rich_document@1".to_string(),
        update_b64: base64::engine::general_purpose::STANDARD.encode(&update),
        update_sha256: sha256_hex(&update),
        state_vector_before: before.encode(),
        state_vector_after: after.encode(),
        encoding: YJS_UPDATE_ENCODING_V1.to_string(),
    }
}

mod mt_067_yjs_bridge {
    use super::*;
    use handshake_core::kernel::crdt::yjs_bridge::{
        envelope_to_update_record, push_yjs_update, validate_yjs_update_envelope,
        YjsEnvelopeValidationError, YjsPushDenialReasonV1, YjsPushOutcomeV1, MAX_YJS_UPDATE_BYTES,
    };
    use serde_json::json;
    use uuid::Uuid;

    #[test]
    fn envelope_serde_round_trip_is_lossless() {
        let actor =
            KnowledgeActorIdV1::new(KnowledgeActorKind::Operator, "op-mt067").expect("actor");
        let mut before = KnowledgeStateVectorV1::new();
        let site = derive_knowledge_site_id("ws-067", "crdt-067", &actor);
        let mut after = before.clone();
        after.increment(&site.site_id);
        let env = envelope(
            "ws-067",
            "doc-067",
            "crdt-067",
            "u-067",
            &actor,
            "sr-067",
            b"yjs-update-bytes",
            &before,
            &after,
        );
        let json_form = serde_json::to_string(&env).expect("serialize");
        let back: YjsUpdateEnvelopeV1 = serde_json::from_str(&json_form).expect("deserialize");
        assert_eq!(back, env);

        // Validation accepts and exposes typed parts.
        let validated = validate_yjs_update_envelope(&env).expect("valid envelope");
        assert_eq!(
            validated.update_bytes,
            yjs_text_update(site.yjs_client_id, b"yjs-update-bytes")
        );
        assert_eq!(validated.actor, actor);
        assert_eq!(validated.before, before);
        assert_eq!(validated.after, after);

        // Record conversion carries every attribution + causal field.
        let record = envelope_to_update_record(&env, &validated, 1, "evt-067");
        assert_eq!(record.update_seq, 1);
        assert_eq!(record.actor_id, actor.canonical());
        assert_eq!(record.state_vector_after, after.encode());
        assert_eq!(record.update_sha256, env.update_sha256);
        assert!(record
            .update_bytes_ref
            .starts_with("surreal://kernel_crdt_updates/"));
        before.increment(&site.site_id);
    }

    #[test]
    fn envelope_validation_fails_closed() {
        let actor =
            KnowledgeActorIdV1::new(KnowledgeActorKind::Operator, "op-mt067").expect("actor");
        let site = derive_knowledge_site_id("ws-067", "crdt-067", &actor);
        let before = KnowledgeStateVectorV1::new();
        let mut after = before.clone();
        after.increment(&site.site_id);
        let good = envelope(
            "ws-067", "doc-067", "crdt-067", "u-067", &actor, "sr-067", b"bytes", &before, &after,
        );

        // Hash mismatch.
        let mut bad_hash = good.clone();
        bad_hash.update_sha256 = sha256_hex(b"other-bytes");
        assert!(validate_yjs_update_envelope(&bad_hash)
            .expect_err("hash mismatch fails")
            .iter()
            .any(|error| matches!(error, YjsEnvelopeValidationError::UpdateHashMismatch { .. })));

        // Non-base64 payload.
        let mut bad_b64 = good.clone();
        bad_b64.update_b64 = "!!!not-base64!!!".to_string();
        assert!(validate_yjs_update_envelope(&bad_b64)
            .expect_err("bad base64 fails")
            .iter()
            .any(|error| matches!(
                error,
                YjsEnvelopeValidationError::UpdateBytesNotBase64 { .. }
            )));

        // Site id must match the deterministic derivation.
        let mut wrong_site = good.clone();
        wrong_site.site_id = "site-0000000000000000".to_string();
        assert!(validate_yjs_update_envelope(&wrong_site)
            .expect_err("foreign site id fails")
            .iter()
            .any(|error| matches!(error, YjsEnvelopeValidationError::SiteIdMismatch { .. })));

        // after must strictly dominate before AND advance the own site.
        let mut no_advance = good.clone();
        no_advance.state_vector_after = no_advance.state_vector_before.clone();
        assert!(validate_yjs_update_envelope(&no_advance)
            .expect_err("non-advancing vector fails")
            .iter()
            .any(|error| matches!(
                error,
                YjsEnvelopeValidationError::AfterDoesNotDominateBefore { .. }
            )));
    }

    const WS: &str = "ws-184";
    const DOC: &str = "doc-184";
    const CRDT: &str = "crdt-184";

    fn editor() -> KnowledgeActorIdV1 {
        KnowledgeActorIdV1::new(KnowledgeActorKind::Operator, "op-184").expect("actor")
    }

    fn editor_client() -> u32 {
        derive_knowledge_site_id(WS, CRDT, &editor()).yjs_client_id
    }

    /// The first push of [`editor`] with exactly these update bytes.
    fn with_bytes(bytes: &[u8]) -> YjsUpdateEnvelopeV1 {
        let before = KnowledgeStateVectorV1::new();
        let mut after = before.clone();
        after.increment(&derive_knowledge_site_id(WS, CRDT, &editor()).site_id);
        YjsUpdateEnvelopeV1 {
            update_b64: base64::engine::general_purpose::STANDARD.encode(bytes),
            update_sha256: sha256_hex(bytes),
            ..envelope(
                WS,
                DOC,
                CRDT,
                "u-184",
                &editor(),
                "sr-184",
                b"replaced",
                &before,
                &after,
            )
        }
    }

    fn refusals(bytes: &[u8]) -> Vec<YjsEnvelopeValidationError> {
        validate_yjs_update_envelope(&with_bytes(bytes)).expect_err("the update is refused")
    }

    /// An update of `client_id` that only deletes text of client 7.
    fn deleting_update(client_id: u32) -> Vec<u8> {
        let document = Doc::with_client_id(u64::from(client_id));
        let body = document.get_or_insert_text("body");
        let foreign = Update::decode_v1(&yjs_text_update(7, b"foreign text")).expect("update");
        document
            .transact_mut()
            .apply_update(foreign)
            .expect("apply the foreign text");
        let before = document.transact().state_vector();
        body.remove_range(&mut document.transact_mut(), 0, 7);
        let encoded = document.transact().encode_diff_v1(&before);
        encoded
    }

    /// Unsigned number as Yjs writes it.
    fn number(mut value: u64) -> Vec<u8> {
        let mut bytes = Vec::new();
        while value >= 0x80 {
            bytes.push(value as u8 | 0x80);
            value >>= 7;
        }
        bytes.push(value as u8);
        bytes
    }

    fn join(parts: &[&[u8]]) -> Vec<u8> {
        parts.concat()
    }

    #[test]
    fn an_update_must_be_yjs_content_of_the_own_client() {
        let own = yjs_text_update(editor_client(), b"own text");
        validate_yjs_update_envelope(&with_bytes(&own)).expect("own text is valid");

        for (what, bytes) in [
            ("invented bytes", b"yjs-update-bytes".to_vec()),
            ("a cut update", own[..own.len() - 1].to_vec()),
            ("bytes after the end", join(&[&own, &[0]])),
        ] {
            let errors = refusals(&bytes);
            assert!(
                matches!(
                    errors.as_slice(),
                    [YjsEnvelopeValidationError::UpdateBytesNotYjsV1 { .. }]
                ),
                "{what}: {errors:?}"
            );
        }

        let foreign = editor_client() ^ 1;
        assert_eq!(
            refusals(&yjs_text_update(foreign, b"foreign text")),
            [YjsEnvelopeValidationError::UpdateForeignClientId {
                expected: u64::from(editor_client()),
                found: u64::from(foreign),
            }]
        );
        assert_eq!(
            refusals(Update::EMPTY_V1),
            [YjsEnvelopeValidationError::UpdateChangesNothing]
        );
    }

    #[test]
    fn an_update_that_only_deletes_is_valid() {
        let bytes = deleting_update(editor_client());
        assert_eq!(bytes[0], 0, "no client inserts anything: {bytes:?}");
        let validated = validate_yjs_update_envelope(&with_bytes(&bytes)).expect("valid envelope");
        assert_eq!(validated.update_bytes, bytes);
    }

    /// The content that the Tiptap collaboration extension writes: XML elements with attributes,
    /// formatted text, nested values, and text outside ASCII.
    #[test]
    fn rich_document_content_is_valid() {
        use yrs::types::Attrs;
        use yrs::{Any, Xml, XmlElementPrelim, XmlFragment, XmlTextPrelim};

        let document = Doc::with_client_id(u64::from(editor_client()));
        let fragment = document.get_or_insert_xml_fragment("default");
        {
            let mut txn = document.transact_mut();
            let heading = fragment.push_back(&mut txn, XmlElementPrelim::empty("heading"));
            heading.insert_attribute(&mut txn, "level", 2i64);
            heading.push_back(&mut txn, XmlTextPrelim::new("Grüße 👋"));
            let cell = fragment.push_back(&mut txn, XmlElementPrelim::empty("tableCell"));
            let nested = Any::from_json(r#"{"colwidth":[120,null],"more":{"on":true,"f":0.1}}"#)
                .expect("nested value");
            cell.insert_attribute(&mut txn, "attrs", nested);
            let text = cell.push_back(&mut txn, XmlTextPrelim::new("bold and linked"));
            let link = Any::from_json(r#"{"href":"https://example.com"}"#).expect("link");
            text.format(
                &mut txn,
                0,
                4,
                Attrs::from([("bold".into(), Any::Bool(true)), ("link".into(), link)]),
            );
            text.remove_range(&mut txn, 5, 3);
        }
        let bytes = document
            .transact()
            .encode_state_as_update_v1(&yrs::StateVector::default());
        validate_yjs_update_envelope(&with_bytes(&bytes)).expect("rich content is valid");
    }

    /// Bytes that make the plain decoder reserve huge memory, nest without an end, overflow or
    /// read invalid text. Each is refused as an ordinary validation error.
    #[test]
    fn hostile_update_bytes_are_refused_without_a_panic() {
        let huge = number(u64::from(u32::MAX));
        let client = number(u64::from(editor_client()));
        // One client with `count` blocks from clock 0, then an empty delete set.
        let blocks =
            |count: u64, blocks: &[u8]| join(&[&[1], &number(count), &client, &[0], blocks, &[0]]);
        // One item under the root type "a": info byte, named parent, content.
        let item = |kind: u8, content: &[u8]| join(&[&[kind, 1, 1, b'a'], content]);
        let one_item = |kind: u8, content: &[u8]| blocks(1, &item(kind, content));
        let delete_set = |clients: u64, entries: &[u8]| join(&[&[0], &number(clients), entries]);
        let many_clients: Vec<u8> = (0..5000u64)
            .flat_map(|client| join(&[&number(client << 20), &[1, 0, 1]]))
            .collect();

        for (what, bytes) in [
            ("client count", huge.clone()),
            ("block count", join(&[&[1], &huge, &client, &[0]])),
            (
                "clock overflow",
                join(&[&[1, 1], &client, &huge, &[0, 1, 0]]),
            ),
            ("value count", one_item(8, &huge)),
            ("array length", one_item(8, &join(&[&[1, 117], &huge]))),
            ("map length", one_item(8, &join(&[&[1, 118], &huge]))),
            (
                "nesting",
                one_item(8, &join(&[&[1], &[117u8, 1].repeat(100_000), &[127]])),
            ),
            (
                "JSON nesting",
                one_item(5, &join(&[&number(100_000), &[b'['; 100_000]])),
            ),
            (
                "signed overflow",
                one_item(8, &join(&[&[1, 125], &[0xff; 10], &[1]])),
            ),
            ("invalid text", one_item(4, &[2, 0xff, 0xfe])),
            ("text length", one_item(4, &huge)),
            ("old JSON content", one_item(2, &[1, 1, b'1'])),
            ("move", one_item(11, &[1, 1, 0])),
            ("unknown content", one_item(15, &[1])),
            ("unknown shared type", one_item(7, &[15])),
            (
                "subdocuments",
                blocks(1025, &item(9, &[0, 126]).repeat(1025)),
            ),
            ("endless number", vec![0xff; 32]),
            ("delete set clients", delete_set(5000, &many_clients)),
            ("delete set ranges", delete_set(1, &join(&[&[7], &huge]))),
            (
                "delete set overflow",
                delete_set(1, &join(&[&[7, 1], &huge, &[1]])),
            ),
            (
                "client id above 53 bits",
                delete_set(1, &join(&[&number(1 << 53), &[1, 0, 1]])),
            ),
        ] {
            let errors = refusals(&bytes);
            assert!(
                matches!(
                    errors.as_slice(),
                    [YjsEnvelopeValidationError::UpdateBytesNotYjsV1 { .. }]
                ),
                "{what}: {errors:?}"
            );
        }

        // The same builder makes a valid update, so the cases above fail for their own reason.
        validate_yjs_update_envelope(&with_bytes(&one_item(4, &[2, b'o', b'k'])))
            .expect("a well-formed item is valid");
        assert_eq!(
            refusals(&vec![0; MAX_YJS_UPDATE_BYTES + 1]),
            [YjsEnvelopeValidationError::UpdateBytesTooLarge]
        );
    }

    /// The next vector is the stored head with one step of the own site, also when the update
    /// only deletes. A refused push stores nothing.
    #[tokio::test]
    async fn a_push_advances_the_head_by_one_step_of_its_own_site() {
        let backend = embedded_backend_or_blocked().await;
        let db = backend.database.clone();
        let own_site = derive_knowledge_site_id(WS, CRDT, &editor()).site_id;
        let empty = KnowledgeStateVectorV1::new();
        let mut head = empty.clone();
        head.increment(&own_site);
        let mut jump = head.clone();
        jump.increment(&own_site);
        let mut foreign = head.clone();
        foreign.increment("site-of-another");

        for after in [jump, foreign] {
            let push = envelope(
                WS,
                DOC,
                CRDT,
                "u-refused",
                &editor(),
                "sr-184",
                b"text",
                &empty,
                &after,
            );
            match push_yjs_update(db.as_ref(), &push).await.expect("push") {
                YjsPushOutcomeV1::Denied { denial } => match denial.reason {
                    YjsPushDenialReasonV1::EnvelopeInvalid { messages } => assert!(
                        messages
                            .iter()
                            .any(|message| message.contains(&head.encode())),
                        "{messages:?}"
                    ),
                    other => panic!("an invalid vector is refused as such, got {other:?}"),
                },
                other => panic!("{} is refused, got {other:?}", after.encode()),
            }
        }
        let updates = db
            .list_kernel_crdt_updates(WS, DOC, CRDT)
            .await
            .expect("updates");
        assert!(updates.is_empty(), "{updates:?}");
        let events = db
            .list_kernel_events_for_aggregate("knowledge_crdt_document", CRDT)
            .await
            .expect("events");
        assert!(events.is_empty(), "{events:?}");

        let deletion = with_bytes(&deleting_update(editor_client()));
        match push_yjs_update(db.as_ref(), &deletion).await.expect("push") {
            YjsPushOutcomeV1::Stored {
                update_seq,
                head_state_vector,
                ..
            } => {
                assert_eq!(update_seq, 1);
                assert_eq!(head_state_vector, head.encode());
            }
            other => panic!("the deletion is stored, got {other:?}"),
        }

        drop(db);
        backend
            .close_and_remove()
            .await
            .expect("close and remove the embedded store");
    }

    /// A signed-in push that the store refuses for a technical reason: no event stays behind, and
    /// the answer is a server error, not the constant 403.
    #[tokio::test]
    async fn http_push_refused_by_the_store_leaves_no_event_and_is_no_denial() {
        use handshake_core::kernel::{KernelActor, KernelEventType, NewKernelEvent};

        let backend = embedded_backend_or_blocked().await;
        let base_url = serve_knowledge_crdt(&backend).await;
        let account = AccountFixture::install(&backend.storage).await;
        let client = account.client();
        let suffix = Uuid::now_v7().simple().to_string();
        let ws = owned_workspace(&backend, &account).await;
        let doc = owned_document(&base_url, &client, &ws, &format!("atomic-{suffix}")).await;
        let crdt_doc = format!("crdt-atomic-{suffix}");
        let actor =
            KnowledgeActorIdV1::new(KnowledgeActorKind::Operator, "op-atomic").expect("actor");
        let site = derive_knowledge_site_id(&ws, &crdt_doc, &actor);
        let empty = KnowledgeStateVectorV1::new();
        let mut after = empty.clone();
        after.increment(&site.site_id);
        let update = |document_id: &str| {
            envelope(
                &ws,
                document_id,
                &crdt_doc,
                "u-1",
                &actor,
                "sr-atomic",
                b"atomic-bytes",
                &empty,
                &after,
            )
        };

        // An update of another document holds the bytes reference that the push needs.
        let holder = update("doc-holder");
        let holder_event = backend
            .database
            .append_kernel_event(
                NewKernelEvent::builder(
                    "KTR-CRDT-ATOMIC",
                    "SR-CRDT-ATOMIC",
                    KernelEventType::ArtifactStored,
                    KernelActor::System("crdt-atomic-test".to_string()),
                )
                .aggregate("crdt_atomic_test", "holder")
                .idempotency_key(format!("crdt-atomic-holder:{suffix}"))
                .source_component("knowledge_crdt_bridge_api_tests")
                .payload(json!({"holder": true}))
                .build()
                .expect("holder event"),
            )
            .await
            .expect("append holder event");
        let validated = validate_yjs_update_envelope(&holder).expect("holder envelope");
        let record = envelope_to_update_record(&holder, &validated, 1, &holder_event.event_id);
        backend
            .database
            .append_kernel_crdt_update(record, validated.update_bytes.clone())
            .await
            .expect("holder update");

        let response = client
            .post(format!("{base_url}/knowledge/crdt/updates/push"))
            .json(&json!({ "envelope": update(&doc) }))
            .send()
            .await
            .expect("push request");
        let status = response.status();
        let body = response.text().await.expect("push body");
        assert_eq!(status, reqwest::StatusCode::INTERNAL_SERVER_ERROR, "{body}");

        let events = backend
            .database
            .list_kernel_events_for_aggregate("knowledge_crdt_document", &crdt_doc)
            .await
            .expect("events");
        assert!(
            events.is_empty(),
            "the refused push left an event: {events:?}"
        );
        let updates = backend
            .database
            .list_kernel_crdt_updates(&ws, &doc, &crdt_doc)
            .await
            .expect("updates");
        assert!(updates.is_empty(), "{updates:?}");
    }

    /// Real HTTP push/pull cycle against embedded storage: push two updates from
    /// two actors, pull them back byte-identical and ordered, replay a
    /// duplicate push idempotently, and receive typed 409 denials for stale
    /// bases. Navigation receipts carry actor/session/correlation
    /// (spec 2.3.13.11 backend-navigation MUST).
    #[tokio::test]
    async fn http_push_pull_round_trip_with_navigation_receipts() {
        let backend = embedded_backend_or_blocked().await;
        let base_url = serve_knowledge_crdt(&backend).await;
        let account = AccountFixture::install(&backend.storage).await;
        let client = account.client();
        let suffix = Uuid::now_v7().simple().to_string();
        let ws = owned_workspace(&backend, &account).await;
        let doc = owned_document(&base_url, &client, &ws, &format!("mt067-{suffix}")).await;
        let crdt_doc = format!("crdt-mt067-{suffix}");
        let operator =
            KnowledgeActorIdV1::new(KnowledgeActorKind::Operator, "op-http").expect("actor");
        let model =
            KnowledgeActorIdV1::new(KnowledgeActorKind::LocalModel, "lm-http").expect("actor");
        let op_site = derive_knowledge_site_id(&ws, &crdt_doc, &operator);
        let lm_site = derive_knowledge_site_id(&ws, &crdt_doc, &model);

        // Push update 1 (operator).
        let empty = KnowledgeStateVectorV1::new();
        let mut sv1 = empty.clone();
        sv1.increment(&op_site.site_id);
        let env1 = envelope(
            &ws,
            &doc,
            &crdt_doc,
            "http-u1",
            &operator,
            "sr-op",
            b"op-bytes-1",
            &empty,
            &sv1,
        );
        let response = client
            .post(format!("{base_url}/knowledge/crdt/updates/push"))
            .json(&json!({ "envelope": env1 }))
            .send()
            .await
            .expect("push request");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = response.json().await.expect("json body");
        assert_eq!(body["result"]["outcome"], "stored");
        assert_eq!(body["result"]["update_seq"], 1);
        assert_eq!(body["receipt"]["actor_id"], operator.canonical());
        assert_eq!(body["receipt"]["operation"], "push_update");
        assert_eq!(
            body["receipt"]["target_authority_ref"],
            format!("surreal://kernel_crdt_updates/{crdt_doc}")
        );

        // Push update 2 (model) on the new head.
        let mut sv2 = sv1.clone();
        sv2.increment(&lm_site.site_id);
        let env2 = envelope(
            &ws,
            &doc,
            &crdt_doc,
            "http-u2",
            &model,
            "sr-lm",
            b"lm-bytes-2",
            &sv1,
            &sv2,
        );
        let response = client
            .post(format!("{base_url}/knowledge/crdt/updates/push"))
            .json(&json!({ "envelope": env2 }))
            .send()
            .await
            .expect("push request");
        assert_eq!(response.status(), reqwest::StatusCode::OK);

        // Duplicate push replays idempotently.
        let response = client
            .post(format!("{base_url}/knowledge/crdt/updates/push"))
            .json(&json!({ "envelope": env2 }))
            .send()
            .await
            .expect("push request");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = response.json().await.expect("json body");
        assert_eq!(body["result"]["outcome"], "already_stored");

        // Stale base push is a typed 409, never silent.
        let mut stale_after = empty.clone();
        stale_after.increment(&lm_site.site_id);
        let stale = envelope(
            &ws,
            &doc,
            &crdt_doc,
            "http-u3",
            &model,
            "sr-lm",
            b"stale-bytes",
            &empty,
            &stale_after,
        );
        let response = client
            .post(format!("{base_url}/knowledge/crdt/updates/push"))
            .json(&json!({ "envelope": stale }))
            .send()
            .await
            .expect("push request");
        assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
        let body: serde_json::Value = response.json().await.expect("json body");
        assert_eq!(body["result"]["outcome"], "denied");
        assert_eq!(body["result"]["denial"]["reason"]["code"], "stale_base");
        assert_eq!(body["result"]["denial"]["reason"]["head_update_seq"], 2);

        // Pull everything back: ordered, byte-identical, with head info.
        let response = client
            .get(format!("{base_url}/knowledge/crdt/updates/pull"))
            .query(&[
                ("workspace_id", ws.as_str()),
                ("document_id", doc.as_str()),
                ("crdt_document_id", crdt_doc.as_str()),
                ("since_update_seq", "0"),
                ("document_schema_id", "hsk.doc.rich_document@1"),
                ("actor_id", "local_model:lm-http"),
                ("session_id", "sr-lm"),
                ("correlation_id", "corr-pull-1"),
            ])
            .send()
            .await
            .expect("pull request");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = response.json().await.expect("json body");
        let updates = body["result"]["updates"].as_array().expect("updates array");
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0]["update_id"], "http-u1");
        assert_eq!(updates[1]["update_id"], "http-u2");
        assert_eq!(
            updates[0]["update_b64"],
            base64::engine::general_purpose::STANDARD
                .encode(yjs_text_update(op_site.yjs_client_id, b"op-bytes-1"))
        );
        assert_eq!(updates[1]["actor_id"], model.canonical());
        assert_eq!(body["result"]["head_update_seq"], 2);
        assert_eq!(body["result"]["head_state_vector"], sv2.encode());
        assert_eq!(body["receipt"]["correlation_id"], "corr-pull-1");

        // Incremental pull from seq 1 returns only the tail.
        let response = client
            .get(format!("{base_url}/knowledge/crdt/updates/pull"))
            .query(&[
                ("workspace_id", ws.as_str()),
                ("document_id", doc.as_str()),
                ("crdt_document_id", crdt_doc.as_str()),
                ("since_update_seq", "1"),
                ("document_schema_id", "hsk.doc.rich_document@1"),
                ("actor_id", "local_model:lm-http"),
                ("session_id", "sr-lm"),
                ("correlation_id", "corr-pull-2"),
            ])
            .send()
            .await
            .expect("pull request");
        let body: serde_json::Value = response.json().await.expect("json body");
        let updates = body["result"]["updates"].as_array().expect("updates array");
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0]["update_id"], "http-u2");

        // Backend-navigation ids are REQUIRED (spec 2.3.13.11): missing
        // actor/session/correlation is a 400, not a silent read.
        let response = client
            .get(format!("{base_url}/knowledge/crdt/updates/pull"))
            .query(&[
                ("workspace_id", ws.as_str()),
                ("document_id", doc.as_str()),
                ("crdt_document_id", crdt_doc.as_str()),
                ("document_schema_id", "hsk.doc.rich_document@1"),
                ("actor_id", ""),
                ("session_id", "sr-lm"),
                ("correlation_id", "corr-pull-3"),
            ])
            .send()
            .await
            .expect("pull request");
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    }
}

mod mt_075_conflict_ui {
    use super::*;
    use handshake_core::kernel::crdt::save_semantics::save_rich_document_draft;
    use uuid::Uuid;

    /// Conflict UI state over HTTP: a stale save leaves a durable receipt;
    /// the endpoint renders it as a typed conflict entry with base/ours/
    /// theirs revisions, the conflicting actor, and resolution options.
    #[tokio::test]
    async fn conflict_state_endpoint_serves_typed_conflicts_from_receipts() {
        let backend = embedded_backend_or_blocked().await;
        let db = backend.database.clone();
        let pool = backend.storage.clone();
        let base_url = serve_knowledge_crdt(&backend).await;
        let account = AccountFixture::install(&backend.storage).await;
        let client = account.client();
        let suffix = Uuid::now_v7().simple().to_string();
        let ws = owned_workspace(&backend, &account).await;
        let doc = owned_document(&base_url, &client, &ws, &format!("mt075-{suffix}")).await;
        let crdt_doc = format!("crdt-mt075-{suffix}");
        let operator =
            KnowledgeActorIdV1::new(KnowledgeActorKind::Operator, "op-ui").expect("actor");
        let model =
            KnowledgeActorIdV1::new(KnowledgeActorKind::LocalModel, "lm-ui").expect("actor");
        let op_site = derive_knowledge_site_id(&ws, &crdt_doc, &operator);
        let lm_site = derive_knowledge_site_id(&ws, &crdt_doc, &model);

        // Operator lands head; model collides from the same base.
        // MT-109 C2: root seed (save_rich_document_draft on synthetic doc/crdt ids) kept; the
        // conflict_state route reads its receipts.
        let empty = KnowledgeStateVectorV1::new();
        let mut head = empty.clone();
        head.increment(&op_site.site_id);
        save_rich_document_draft(
            db.as_ref(),
            &pool,
            &envelope(
                &ws, &doc, &crdt_doc, "ui-u1", &operator, "sr-op", b"op-ui-1", &empty, &head,
            ),
        )
        .await
        .expect("save flow");
        let mut model_after = empty.clone();
        model_after.increment(&lm_site.site_id);
        save_rich_document_draft(
            db.as_ref(),
            &pool,
            &envelope(
                &ws,
                &doc,
                &crdt_doc,
                "ui-u2",
                &model,
                "sr-lm",
                b"lm-ui-1",
                &empty,
                &model_after,
            ),
        )
        .await
        .expect("save flow");

        // The endpoint renders the durable conflict.
        let response = client
            .get(format!("{base_url}/knowledge/crdt/conflict_state"))
            .query(&[
                ("workspace_id", ws.as_str()),
                ("document_id", doc.as_str()),
                ("crdt_document_id", crdt_doc.as_str()),
                ("actor_id", "operator:op-ui"),
                ("session_id", "sr-op"),
                ("correlation_id", "corr-ui-1"),
            ])
            .send()
            .await
            .expect("conflict_state request");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = response.json().await.expect("json body");
        let result = &body["result"];
        assert_eq!(
            result["schema_id"],
            "hsk.kernel.knowledge_conflict_ui_state@1"
        );
        assert_eq!(result["head_update_seq"], 1);
        assert_eq!(result["head_state_vector"], head.encode());

        let conflicts = result["conflicts"].as_array().expect("conflicts array");
        assert_eq!(conflicts.len(), 1);
        let conflict = &conflicts[0];
        assert_eq!(conflict["kind"], "stale_draft_save");
        assert_eq!(
            conflict["conflicting_actors"][0]["actor_id"],
            model.canonical()
        );
        assert_eq!(conflict["base"]["state_vector"], empty.encode());
        assert_eq!(conflict["ours"]["state_vector"], head.encode());
        assert_eq!(conflict["theirs"]["state_vector"], model_after.encode());
        assert_eq!(conflict["theirs"]["update_id"], "ui-u2");
        let options = conflict["resolution_options"]
            .as_array()
            .expect("options array");
        assert!(options
            .iter()
            .any(|option| option["option"] == "pull_merge_resubmit"));
        assert!(options
            .iter()
            .any(|option| option["option"] == "adopt_server_head"));
        assert!(!conflict["denial_receipt_id"].as_str().unwrap().is_empty());
        assert!(!conflict["event_ledger_event_id"]
            .as_str()
            .unwrap()
            .is_empty());

        // Navigation receipt echoes the caller identification.
        assert_eq!(body["receipt"]["operation"], "conflict_state");
        assert_eq!(body["receipt"]["actor_id"], "operator:op-ui");

        // A clean document reports an empty conflict list (not an error).
        let response = client
            .get(format!("{base_url}/knowledge/crdt/conflict_state"))
            .query(&[
                ("workspace_id", ws.as_str()),
                ("document_id", doc.as_str()),
                ("crdt_document_id", "crdt-clean-doc"),
                ("actor_id", "operator:op-ui"),
                ("session_id", "sr-op"),
                ("correlation_id", "corr-ui-2"),
            ])
            .send()
            .await
            .expect("conflict_state request");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = response.json().await.expect("json body");
        assert_eq!(body["result"]["conflicts"].as_array().unwrap().len(), 0);
    }
}
