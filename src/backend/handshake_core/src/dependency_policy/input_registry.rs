//! WP-KERNEL-009 / MT-023 — ModelTensorInputBoundary.
//!
//! Model/GGUF/tensor inputs are *data artifacts*, never runtime authority,
//! storage authority, or proof shortcuts. This module enforces the boundary
//! with a declare-before-use registry:
//!
//! - every external runtime input must be DECLARED (kind + path + declaring
//!   surface) before any consumer may validate/use it;
//! - the kind must be one of the allowlist vocabulary ([`RuntimeInputKind`]),
//!   and the path's extension must classify to that same kind — a `.exe`
//!   cannot be declared as a model, a `.gguf` cannot masquerade as a tensor;
//! - CUI-portable declarations additionally pass through the MT-022
//!   [`CuiPortableGate`] (closed by default);
//! - undeclared paths and undeclarable kinds are rejected with typed errors
//!   (negative tests below).
//!
//! The registry holds declarations only — it never loads, copies, or executes
//! the artifact, keeping "data artifact" a structural property.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use thiserror::Error;

use super::cui_gate::{CuiGateError, CuiPortableGate};
use super::RuntimeInputKind;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum RuntimeInputError {
    #[error(
        "undeclarable runtime input {path}: extension does not map to any allowed external \
         runtime input kind (allowed kinds: model_gguf, model_safetensors, tensor_artifact, cui_portable_artifact)"
    )]
    UndeclarableKind { path: String },
    #[error(
        "runtime input kind mismatch for {path}: declared {declared} but path classifies as {classified}"
    )]
    KindMismatch {
        path: String,
        declared: String,
        classified: String,
    },
    #[error("runtime input {path} is not declared; declare it before use (MT-023 boundary)")]
    UndeclaredInput { path: String },
    #[error("duplicate declaration for runtime input {path}")]
    DuplicateDeclaration { path: String },
    #[error("declaring surface must be non-empty (e.g. \"model_runtime\")")]
    MissingDeclaringSurface,
    #[error(transparent)]
    CuiGate(#[from] CuiGateError),
}

/// A single declared external runtime input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeInputDeclaration {
    pub kind: RuntimeInputKind,
    pub path: PathBuf,
    /// Product surface that owns the input (e.g. "model_runtime").
    pub declared_by: String,
}

/// Declare-before-use registry for operator-provided runtime inputs.
#[derive(Debug, Default)]
pub struct RuntimeInputRegistry {
    gate: CuiPortableGate,
    declarations: BTreeMap<PathBuf, RuntimeInputDeclaration>,
}

impl RuntimeInputRegistry {
    /// Registry with the default (closed) CUI gate — the WP-009 configuration.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registry with an explicitly provided CUI gate (an owning WP that holds
    /// an operator grant constructs the open gate itself, MT-022).
    pub fn with_cui_gate(gate: CuiPortableGate) -> Self {
        RuntimeInputRegistry {
            gate,
            declarations: BTreeMap::new(),
        }
    }

    /// Declares an input before use. The path extension must classify to
    /// `kind`; CUI-portable kinds require the gate to be open.
    pub fn declare(
        &mut self,
        kind: RuntimeInputKind,
        path: &Path,
        declared_by: &str,
    ) -> Result<&RuntimeInputDeclaration, RuntimeInputError> {
        if declared_by.trim().is_empty() {
            return Err(RuntimeInputError::MissingDeclaringSurface);
        }
        let classified = RuntimeInputKind::classify_path(path).ok_or_else(|| {
            RuntimeInputError::UndeclarableKind {
                path: path.display().to_string(),
            }
        })?;
        if classified != kind {
            return Err(RuntimeInputError::KindMismatch {
                path: path.display().to_string(),
                declared: kind.as_str().to_string(),
                classified: classified.as_str().to_string(),
            });
        }
        self.gate.permit(kind)?;
        let key = path.to_path_buf();
        if self.declarations.contains_key(&key) {
            return Err(RuntimeInputError::DuplicateDeclaration {
                path: path.display().to_string(),
            });
        }
        let declaration = RuntimeInputDeclaration {
            kind,
            path: key.clone(),
            declared_by: declared_by.trim().to_string(),
        };
        self.declarations.insert(key.clone(), declaration);
        Ok(self.declarations.get(&key).expect("just inserted"))
    }

    /// Validates that `path` was declared before use. The boundary check every
    /// consumer calls before touching an operator-provided artifact.
    pub fn validate_use(&self, path: &Path) -> Result<&RuntimeInputDeclaration, RuntimeInputError> {
        self.declarations
            .get(path)
            .ok_or_else(|| RuntimeInputError::UndeclaredInput {
                path: path.display().to_string(),
            })
    }

    pub fn declarations(&self) -> impl Iterator<Item = &RuntimeInputDeclaration> {
        self.declarations.values()
    }

    pub fn len(&self) -> usize {
        self.declarations.len()
    }

    pub fn is_empty(&self) -> bool {
        self.declarations.is_empty()
    }
}
