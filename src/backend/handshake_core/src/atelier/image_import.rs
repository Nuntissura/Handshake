//! The stored record of a picture taken in from a folder (MT-025).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use surrealdb::types::{Datetime, RecordId, SurrealValue, Uuid as SurrealUuid};
use uuid::Uuid;

use super::{
    atelier_event_sql, event_family, uuid_from_record_link, AtelierError, AtelierResult,
    AtelierStore,
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImageImportRecord {
    pub import_id: Uuid,
    pub idempotency_key: String,
    pub source_kind: String,
    pub status: String,
    pub requested_by: String,
    pub normalized_url: Option<String>,
    pub source_url_hash: String,
    pub source_host: Option<String>,
    pub source_label: Option<String>,
    pub expected_mime: Option<String>,
    pub capability_profile_id: Option<String>,
    pub capability_grant_ref: Option<String>,
    pub required_capabilities: serde_json::Value,
    pub asset_id: Option<Uuid>,
    pub artifact_ref: Option<String>,
    pub source_provenance: String,
    pub preflight: serde_json::Value,
    pub created_at_utc: DateTime<Utc>,
    pub updated_at_utc: DateTime<Utc>,
}

/// One `atelier_image_import_request` row as the store returns it. The asset
/// link stays raw so a missing link maps cleanly to `None`.
#[derive(SurrealValue)]
struct ImageImportRow {
    import_id: SurrealUuid,
    idempotency_key: String,
    source_kind: String,
    status: String,
    requested_by: String,
    normalized_url: Option<String>,
    source_url_hash: Option<String>,
    source_host: Option<String>,
    source_label: Option<String>,
    expected_mime: Option<String>,
    capability_profile_id: Option<String>,
    capability_grant_ref: Option<String>,
    required_capabilities: serde_json::Value,
    asset_id: Option<RecordId>,
    artifact_ref: Option<String>,
    source_provenance: String,
    preflight: serde_json::Value,
    created_at_utc: Datetime,
    updated_at_utc: Datetime,
}

impl TryFrom<ImageImportRow> for ImageImportRecord {
    type Error = AtelierError;

    fn try_from(row: ImageImportRow) -> AtelierResult<Self> {
        let asset_id = row
            .asset_id
            .as_ref()
            .map(|link| uuid_from_record_link("asset_id", link))
            .transpose()?;
        Ok(ImageImportRecord {
            import_id: row.import_id.into(),
            idempotency_key: row.idempotency_key,
            source_kind: row.source_kind,
            status: row.status,
            requested_by: row.requested_by,
            normalized_url: row.normalized_url,
            source_url_hash: row.source_url_hash.unwrap_or_default(),
            source_host: row.source_host,
            source_label: row.source_label,
            expected_mime: row.expected_mime,
            capability_profile_id: row.capability_profile_id,
            capability_grant_ref: row.capability_grant_ref,
            required_capabilities: row.required_capabilities,
            asset_id,
            artifact_ref: row.artifact_ref,
            source_provenance: row.source_provenance,
            preflight: row.preflight,
            created_at_utc: row.created_at_utc.into(),
            updated_at_utc: row.updated_at_utc.into(),
        })
    }
}

const IMAGE_IMPORT_BY_KEY_STATEMENT: &str = concat!(
    "SELECT ",
    "import_id, idempotency_key, source_kind, status, requested_by, normalized_url, \
     source_url_hash, source_host, source_label, expected_mime, capability_profile_id, \
     capability_grant_ref, required_capabilities, asset_id, artifact_ref, \
     source_provenance, preflight, created_at_utc, updated_at_utc",
    " FROM atelier_image_import_request WHERE idempotency_key = $idempotency_key \
      AND owner_account_id = $auth.account_id LIMIT 1;"
);

#[derive(SurrealValue)]
struct IdempotencyKeyBinding {
    idempotency_key: String,
}

#[derive(Clone, SurrealValue)]
struct CreateClipboardImportBindings {
    record_id: RecordId,
    import_id: SurrealUuid,
    idempotency_key: String,
    requested_by: String,
    asset_ref: RecordId,
    artifact_ref: String,
    source_provenance: String,
    preflight: serde_json::Value,
}

const CREATE_FOLDER_IMPORT_STATEMENT: &str = concat!(
    "RETURN { \
       LET $rid = $domain.record_id; ",
    atelier_event_sql!(),
    " CREATE $rid CONTENT { \
         import_id: $domain.import_id, \
         idempotency_key: $domain.idempotency_key, \
         source_kind: 'folder', \
         status: 'materialized', \
         requested_by: $domain.requested_by, \
         required_capabilities: [], \
         asset_id: $domain.asset_ref, \
         artifact_ref: $domain.artifact_ref, \
         source_provenance: $domain.source_provenance, \
         preflight: $domain.preflight \
       }; \
       RETURN (SELECT ",
    "import_id, idempotency_key, source_kind, status, requested_by, normalized_url, \
     source_url_hash, source_host, source_label, expected_mime, capability_profile_id, \
     capability_grant_ref, required_capabilities, asset_id, artifact_ref, \
     source_provenance, preflight, created_at_utc, updated_at_utc",
    " FROM $rid)[0]; };"
);

impl AtelierStore {
    async fn image_import_by_key(
        &self,
        idempotency_key: &str,
    ) -> AtelierResult<Option<ImageImportRecord>> {
        let bindings = IdempotencyKeyBinding {
            idempotency_key: idempotency_key.to_owned(),
        };
        let row: Option<ImageImportRow> = self
            .store()
            .with_data_operation(move |ctx| {
                Box::pin(async move {
                    ctx.query_first(IMAGE_IMPORT_BY_KEY_STATEMENT, bindings)
                        .await
                })
            })
            .await?;
        row.map(ImageImportRecord::try_from).transpose()
    }

    /// The import request row of one picture taken from a folder. `idempotency_key` is unique
    /// across all accounts, so the caller's key must contain the account; a repeat writes nothing.
    pub(crate) async fn record_folder_image_import(
        &self,
        idempotency_key: String,
        requested_by: &str,
        asset_id: Uuid,
        artifact_ref: &str,
    ) -> AtelierResult<()> {
        if self.image_import_by_key(&idempotency_key).await?.is_some() {
            return Ok(());
        }
        let import_id = Uuid::now_v7();
        let bindings = CreateClipboardImportBindings {
            record_id: RecordId::new("atelier_image_import_request", SurrealUuid::from(import_id)),
            import_id: SurrealUuid::from(import_id),
            idempotency_key,
            requested_by: requested_by.to_owned(),
            asset_ref: RecordId::new("atelier_media_asset", SurrealUuid::from(asset_id)),
            artifact_ref: artifact_ref.to_owned(),
            source_provenance: "folder-import".to_owned(),
            preflight: serde_json::json!({ "artifact_store_binding_verified": true }),
        };
        let written: AtelierResult<Option<ImageImportRow>> = self
            .write_with_event(
                CREATE_FOLDER_IMPORT_STATEMENT,
                bindings,
                event_family::IMAGE_IMPORT_RECORDED,
                "atelier_image_import_request",
                &import_id.to_string(),
                serde_json::json!({
                    "import_id": import_id,
                    "source_kind": "folder",
                    "status": "materialized",
                    "requested_by": requested_by,
                    "asset_id": asset_id,
                    "artifact_ref": artifact_ref,
                    "source_provenance": "folder-import",
                }),
            )
            .await;
        match written {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(AtelierError::Internal(
                "recording a folder image import returned no row".to_owned(),
            )),
            Err(error) => Err(error),
        }
    }
}
