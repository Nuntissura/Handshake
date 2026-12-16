//! An imported JSON file and its evidence share the ingestion grant and transaction.
use super::*;
use handshake_companion::{Capture, Destination, Operation, Refusal, EXTENSION_ORIGIN};

pub(super) fn require_filesystem_root(root: &KnowledgeSourceRoot) -> IngestionResult<()> {
    if root.root_kind == KnowledgeRootKind::ExternalImport
        && root
            .repo_relative_path
            .starts_with("imports/browser-companion/")
    {
        return Err(IngestionError::Validation(
            "Browser selections are imported only through the paired companion".into(),
        ));
    }
    Ok(())
}

fn source_id(capture: &Capture) -> String {
    format!("KSRC-{}", capture.id.replace('-', ""))
}

fn evidence_anchor() -> SpanAnchor {
    SpanAnchor::JsonPointer {
        pointer: "/text".into(),
        jsonl_line: None,
        truncated: false,
    }
}

impl IngestionEngine {
    pub(crate) async fn lookup_companion(
        &self,
        root_id: &str,
        target: &Destination,
        capture: &Operation,
    ) -> Result<Option<String>, Refusal> {
        let scope = crate::storage::surreal::current_record_user_scope().ok_or(Refusal::Changed)?;
        let id = capture.resource();
        let Some(source) = self
            .db
            .get_knowledge_source(&id)
            .await
            .map_err(|_| Refusal::Unavailable)?
        else {
            return Ok(None);
        };
        let provenance = source.provenance;
        let raw = provenance["raw"].as_str().ok_or(Refusal::Used)?;
        let file: Value = serde_json::from_str(raw).map_err(|_| Refusal::Unavailable)?;
        let text = file["text"].as_str().ok_or(Refusal::Unavailable)?;
        if source.workspace_id != target.project
            || source.root_id.as_deref() != Some(root_id)
            || source.content_hash != capture.digest
            || source.stale
            || source.permission_scope != KnowledgePermissionScope::OperatorPrivate
            || source.size_bytes != Some(raw.len() as i64)
            || provenance["capture"] != capture.id
            || hex::encode(Sha256::digest(raw.as_bytes())) != capture.digest
            || file["id"] != capture.id
            || provenance["revision"] != 1
            || provenance["destination"] != json!(target)
            || provenance["extension"] != EXTENSION_ORIGIN
        {
            return Err(Refusal::Used);
        }
        let receipt_id = provenance["receipt"].as_str().ok_or(Refusal::Unavailable)?;
        let receipt = self
            .store
            .get_extraction_receipt(receipt_id)
            .await
            .map_err(|_| Refusal::Unavailable)?
            .ok_or(Refusal::Unavailable)?;
        let spans = self
            .store
            .list_source_spans(&id)
            .await
            .map_err(|_| Refusal::Unavailable)?;
        let events = self
            .db
            .storage()
            .list_account_kernel_events_for_aggregate(
                &scope.session_token,
                scope
                    .channel_binding_hash
                    .as_deref()
                    .ok_or(Refusal::Changed)?,
                "knowledge_ingestion_receipt",
                &id,
            )
            .await
            .map_err(|_| Refusal::Unavailable)?;
        let event_id = source
            .last_index_receipt_event_id
            .ok_or(Refusal::Unavailable)?;
        if receipt.receipt_event_id.as_deref() != Some(&event_id)
            || receipt.workspace_id != target.project
            || receipt.source_id != id
            || receipt.content_hash != capture.digest
            || receipt.status != ExtractionStatus::Success
            || receipt.spans_produced != 1
            || spans.len() != 1
            || spans[0].receipt_id != receipt_id
            || spans[0].anchor != evidence_anchor()
            || spans[0].content != text
            || spans[0].content_hash != hex::encode(Sha256::digest(text.as_bytes()))
            || !events.iter().any(|e| {
                e.event_id == event_id
                    && e.payload["revision"] == 1
                    && e.payload["receipt"] == receipt_id
                    && e.payload["content_hash"] == capture.digest
                    && e.payload["root_id"] == root_id
            })
        {
            return Err(Refusal::Unavailable);
        }
        Ok(Some(receipt_id.to_owned()))
    }

    pub(crate) async fn save_companion(
        &self,
        ctx: &IngestionContext,
        root_id: &str,
        target: &Destination,
        capture: &Capture,
        revoked: &std::sync::atomic::AtomicBool,
        cancelled: &std::sync::atomic::AtomicBool,
        pairing: uuid::Uuid,
    ) -> Result<(), Refusal> {
        let scope = crate::storage::surreal::current_record_user_scope().ok_or(Refusal::Changed)?;
        let workspace_id = target.project.as_str();
        if scope.session_id != ctx.session_run_id
            || scope.workspace_id.as_deref() != Some(workspace_id)
            || ctx.validate().is_err()
        {
            return Err(Refusal::Changed);
        }
        if !scan_text(&capture.raw).is_clean() || !scan_text(&capture.text).is_clean() {
            return Err(Refusal::Invalid);
        }
        let id = source_id(capture);
        let source = RecordId::new("knowledge_sources", id.clone());
        let workspace = RecordId::new("workspaces", workspace_id.to_string());
        let owned = self
            .db
            .storage()
            .prepare_owned_index_resource(ResourceKind::KnowledgeSource, &id, workspace_id)
            .await
            .map_err(|_| Refusal::Changed)?
            .ok_or(Refusal::Changed)?;
        let receipt_id = new_knowledge_id("KREC");
        let receipt = RecordId::new("knowledge_ingestion_receipts", receipt_id.clone());
        let span_id = new_knowledge_id("KSPN");
        let event = NewKernelEvent::builder(
            ctx.kernel_task_run_id.clone(),
            ctx.session_run_id.clone(),
            KernelEventType::ValidationRecorded,
            ctx.actor.clone(),
        )
        .aggregate("knowledge_ingestion_receipt", &id)
        .idempotency_key(format!("companion:{}", capture.id))
        .source_component("knowledge_ingestion")
        .payload(
            scoped_index_payload(
                self.db.storage(),
                json!({
                    "kind":"extraction_receipt","workspace_id":workspace_id,"root_id":root_id,
                    "source_id":id,"receipt":receipt_id,"content_hash":capture.digest,
                    "source_kind":"external_import","revision":1
                }),
            )
            .await
            .map_err(|_| Refusal::Changed)?,
        )
        .build()
        .map_err(|_| Refusal::Invalid)?;
        let (stored, write) = prepare_event(event).map_err(|_| Refusal::Unavailable)?;
        let receipt_event = RecordId::new("kernel_event_ledger", stored.event_id);
        let bindings = CleanIngestionBatchBindings {
            write_fences: Vec::new(),
            owned_resources: vec![owned],
            events: vec![LedgerBulkInsert::from(write)],
            receipt_event: receipt_event.clone(),
            sources: vec![CleanIngestionSourceRow {
                created_in_session_id: Some(RecordId::new(
                    "authenticated_sessions",
                    scope.session_id,
                )),
                id: source.clone(),
                source_id: id,
                workspace_id: workspace.clone(),
                root_id: RecordId::new("knowledge_source_roots", root_id.to_string()),
                source_kind: "file".to_owned(),
                relative_path: format!("{}.json", capture.id),
                content_hash: capture.digest.clone(),
                size_bytes: capture.raw.len() as i64,
                provenance: json!({"source_kind":"external_import","raw":capture.raw,"extension":EXTENSION_ORIGIN,
                    "destination":target,"capture":capture.id,"receipt":receipt_id,"revision":1,"pairing":pairing,
                    "authority":"non_normative_context","receiver_version":env!("CARGO_PKG_VERSION")}),
                permission_scope: "operator_private".into(),
                redaction_state: "none".into(),
                parser_status: "parsed".into(),
                extraction_status: "extracted".into(),
                stale: false,
                last_index_receipt_event_id: None,
            }],
            receipts: vec![CleanIngestionReceiptRow {
                id: receipt.clone(),
                receipt_id,
                workspace_id: workspace.clone(),
                source_id: source.clone(),
                ingestion_run_token: capture.id.clone(),
                extractor_id: "browser-companion".into(),
                extractor_version: "1".into(),
                status: "success".into(),
                error_class: None,
                error_detail: None,
                spans_produced: 1,
                spans_failed: 0,
                redaction_count: 0,
                content_hash: capture.digest.clone(),
                duration_ms: 0,
                receipt_event_id: receipt_event,
            }],
            spans: vec![CleanIngestionSpanRow {
                id: RecordId::new("knowledge_ingestion_spans", span_id.clone()),
                span_id,
                workspace_id: workspace,
                source_id: source,
                receipt_id: receipt,
                span_index: 0,
                anchor_kind: evidence_anchor().kind_str().into(),
                anchor: evidence_anchor().to_json(),
                byte_start: None,
                byte_end: None,
                content: capture.text.clone(),
                content_hash: hex::encode(Sha256::digest(capture.text.as_bytes())),
                redaction_state: "none".into(),
                link_candidates: json!([]),
            }],
        };
        if chrono::Utc::now() >= capture.expires_at {
            return Err(Refusal::Expired);
        }
        if revoked.load(std::sync::atomic::Ordering::Acquire)
            || cancelled.load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(Refusal::Changed);
        }
        let submitted = self
            .db
            .storage()
            .with_data_operation_until_settled(move |database| {
                let active = chrono::Utc::now() < capture.expires_at
                    && !revoked.load(std::sync::atomic::Ordering::Acquire)
                    && !cancelled.load(std::sync::atomic::Ordering::Acquire);
                Box::pin(async move {
                    if !active {
                        return Ok(false);
                    }
                    database
                        .query_values::<surrealdb::types::Value, _>(PERSIST_IMPORT, bindings)
                        .await?;
                    Ok(true)
                })
            })
            .await
            .map_err(|_| Refusal::Unavailable)?;
        if submitted {
            Ok(())
        } else {
            Err(Refusal::Changed)
        }
    }
}
