//! Checks and read-outs of the source references that CastKit stores with its pictures.

use super::{reject_legacy_runtime_ref, AtelierError, AtelierResult};

pub use handshake_ckc_provenance::{
    CkcSourceRefKind, CkcSourceRefReadout, CKC_FOLDER_REF_KIND, CKC_SOURCE_URL_REF_KIND,
};

fn ckc_source_ref_error(
    error: handshake_ckc_provenance::CkcSourceRefError<AtelierError>,
) -> AtelierError {
    match error {
        handshake_ckc_provenance::CkcSourceRefError::Validation(message) => {
            AtelierError::Validation(message)
        }
        handshake_ckc_provenance::CkcSourceRefError::RuntimeRef(error) => error,
    }
}

pub fn optional_ckc_source_ref_readout(
    kind: CkcSourceRefKind,
    value: Option<&str>,
) -> AtelierResult<Option<CkcSourceRefReadout>> {
    handshake_ckc_provenance::optional_ckc_source_ref_readout(
        kind,
        value,
        &mut reject_legacy_runtime_ref,
    )
    .map_err(ckc_source_ref_error)
}

pub fn normalize_optional_ckc_source_ref(
    kind: CkcSourceRefKind,
    field: &str,
    value: &Option<String>,
) -> AtelierResult<Option<String>> {
    handshake_ckc_provenance::normalize_optional_ckc_source_ref(
        kind,
        field,
        value,
        &mut reject_legacy_runtime_ref,
    )
    .map_err(ckc_source_ref_error)
}

/// Read-side redaction: a stored ref that no longer passes
/// [`validate_ckc_source_ref`] (schema drift, a row written before the rule
/// existed) is dropped from API responses instead of being leaked. Callers
/// surface the drop as a `redacted_invalid` status.
pub fn portable_optional_ckc_source_ref(
    kind: CkcSourceRefKind,
    field: &str,
    value: Option<String>,
) -> Option<String> {
    handshake_ckc_provenance::portable_optional_ckc_source_ref(
        kind,
        field,
        value,
        &mut reject_legacy_runtime_ref,
    )
}

pub fn validate_ckc_source_ref(
    kind: CkcSourceRefKind,
    field: &str,
    value: &str,
) -> AtelierResult<()> {
    handshake_ckc_provenance::validate_ckc_source_ref(
        kind,
        field,
        value,
        &mut reject_legacy_runtime_ref,
    )
    .map_err(ckc_source_ref_error)
}
