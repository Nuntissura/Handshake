//! MT-128: Operator Secrets Vault for cloud API keys.
//!
//! Per HBR-INT-005 lane normalisation: cloud API keys MUST be
//! retrievable per-call from a vault, never logged, and the vault
//! itself is operator-managed. The production impl
//! ([`OsKeychainSecretsVault`]) wraps the OS keychain via the
//! `keyring` crate (Windows Credential Manager, macOS Keychain,
//! Linux Secret Service + keyutils). The in-memory impl
//! ([`InMemorySecretsVault`]) backs early integration and tests
//! where touching the real OS keychain is not desired.
//!
//! Both impls satisfy the [`SecretsVault`] trait; either can be
//! wrapped by a [`VaultApiKeyProvider`] adapter to feed the
//! per-runtime `Arc<dyn ApiKeyProvider>` constructor argument of
//! the BYOK runtimes (MT-125 / MT-126).

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use thiserror::Error;
use zeroize::Zeroizing;

use super::openai_byok::{ApiKeyFetchCode, ApiKeyProvider, OpenAiByokError, TransientApiKey};

#[derive(Debug, Error)]
pub enum SecretsVaultError {
    #[error("lane id must not be empty")]
    EmptyLaneId,
    #[error("secret value must not be empty")]
    EmptySecretValue,
    #[error("no secret stored for lane {0}")]
    NoSecretForLane(String),
    #[error("internal vault lock poisoned: {0}")]
    LockPoisoned(String),
    #[error("keychain backend error: {0}")]
    KeychainBackend(String),
}

/// Vault storage abstraction. Concrete impls:
/// - [`InMemorySecretsVault`] (this module; tests + early integration).
/// - [`OsKeychainSecretsVault`] (this module; production, wraps the
///   `keyring` crate against the host OS credential store).
pub trait SecretsVault: Send + Sync {
    /// Store `secret` under `lane`. Takes `&str` (not an owned `String`) so a
    /// caller holding the key in a `secrecy::SecretString` can hand it straight
    /// to the OS keychain without materialising an extra un-zeroized owned copy
    /// on the store path (MT-015 F2).
    fn put(&self, lane: &str, secret: &str) -> Result<(), SecretsVaultError>;
    /// Read the secret for `lane`, wrapped in [`Zeroizing`] so the returned
    /// plaintext is wiped on drop. Presence-probe callers (e.g. the enumeration
    /// registry) that only need to know a key exists drop the value immediately
    /// and never leave un-zeroized plaintext behind (MT-015 F1).
    fn get(&self, lane: &str) -> Result<Zeroizing<String>, SecretsVaultError>;
    fn delete(&self, lane: &str) -> Result<(), SecretsVaultError>;
    fn list_lanes(&self) -> Result<Vec<String>, SecretsVaultError>;
}

/// In-memory impl. NOT for production: secrets live in process
/// memory only. The OS-keychain impl is the production target.
pub struct InMemorySecretsVault {
    state: RwLock<HashMap<String, String>>,
}

impl Default for InMemorySecretsVault {
    fn default() -> Self {
        Self {
            state: RwLock::new(HashMap::new()),
        }
    }
}

impl SecretsVault for InMemorySecretsVault {
    fn put(&self, lane: &str, secret: &str) -> Result<(), SecretsVaultError> {
        if lane.trim().is_empty() {
            return Err(SecretsVaultError::EmptyLaneId);
        }
        if secret.is_empty() {
            return Err(SecretsVaultError::EmptySecretValue);
        }
        let mut guard = self
            .state
            .write()
            .map_err(|err| SecretsVaultError::LockPoisoned(err.to_string()))?;
        guard.insert(lane.to_string(), secret.to_string());
        Ok(())
    }

    fn get(&self, lane: &str) -> Result<Zeroizing<String>, SecretsVaultError> {
        if lane.trim().is_empty() {
            return Err(SecretsVaultError::EmptyLaneId);
        }
        let guard = self
            .state
            .read()
            .map_err(|err| SecretsVaultError::LockPoisoned(err.to_string()))?;
        guard
            .get(lane)
            .map(|value| Zeroizing::new(value.clone()))
            .ok_or_else(|| SecretsVaultError::NoSecretForLane(lane.to_string()))
    }

    fn delete(&self, lane: &str) -> Result<(), SecretsVaultError> {
        if lane.trim().is_empty() {
            return Err(SecretsVaultError::EmptyLaneId);
        }
        let mut guard = self
            .state
            .write()
            .map_err(|err| SecretsVaultError::LockPoisoned(err.to_string()))?;
        guard.remove(lane);
        Ok(())
    }

    fn list_lanes(&self) -> Result<Vec<String>, SecretsVaultError> {
        let guard = self
            .state
            .read()
            .map_err(|err| SecretsVaultError::LockPoisoned(err.to_string()))?;
        let mut lanes: Vec<String> = guard.keys().cloned().collect();
        lanes.sort();
        Ok(lanes)
    }
}

/// Adapter that exposes a [`SecretsVault`] lane as an
/// [`ApiKeyProvider`] for the BYOK runtimes (MT-125 / MT-126).
/// Construct one per lane and pass `Arc::new(adapter)` to
/// `OpenAiByokRuntime::new` / `AnthropicByokRuntime::new`.
pub struct VaultApiKeyProvider<V: SecretsVault> {
    vault: Arc<V>,
    lane: String,
}

impl<V: SecretsVault> VaultApiKeyProvider<V> {
    pub fn new(vault: Arc<V>, lane: impl Into<String>) -> Self {
        Self {
            vault,
            lane: lane.into(),
        }
    }
}

impl<V: SecretsVault> std::fmt::Debug for VaultApiKeyProvider<V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaultApiKeyProvider")
            .field("lane", &self.lane)
            .field("vault", &"<Arc<dyn SecretsVault>>")
            .finish()
    }
}

impl<V: SecretsVault + 'static> ApiKeyProvider for VaultApiKeyProvider<V> {
    fn fetch_api_key(&self) -> Result<TransientApiKey, OpenAiByokError> {
        self.vault
            .get(&self.lane)
            .map(TransientApiKey::from_zeroizing)
            .map_err(map_vault_fetch_error)
    }
}

fn map_vault_fetch_error(err: SecretsVaultError) -> OpenAiByokError {
    OpenAiByokError::ApiKeyFetch {
        code: match err {
            SecretsVaultError::EmptyLaneId => ApiKeyFetchCode::VaultEmptyLaneId,
            SecretsVaultError::EmptySecretValue => ApiKeyFetchCode::VaultEmptySecretValue,
            SecretsVaultError::NoSecretForLane(_) => ApiKeyFetchCode::VaultNoSecretForLane,
            SecretsVaultError::LockPoisoned(_) => ApiKeyFetchCode::VaultLockPoisoned,
            SecretsVaultError::KeychainBackend(_) => ApiKeyFetchCode::VaultKeychainBackend,
        },
    }
}

/// Default service namespace used by [`OsKeychainSecretsVault`]
/// when wiring against the host OS credential store. The vault
/// passes `(service_namespace, lane)` to `keyring::Entry::new`,
/// so collisions across Handshake installs on the same host are
/// avoided by varying the namespace (e.g. with an operator-chosen
/// suffix or a per-install UUID).
#[cfg(feature = "os-keychain")]
pub const HANDSHAKE_KEYCHAIN_SERVICE: &str = "handshake-cloud-keys";

/// Production [`SecretsVault`] impl backed by the host OS
/// credential store via the `keyring` crate.
///
/// Storage targets per platform (selected at compile time via the
/// `keyring` crate features wired in `Cargo.toml`):
/// - Windows: Windows Credential Manager (Generic Credentials).
/// - macOS / iOS: Apple Keychain.
/// - Linux / FreeBSD / OpenBSD: Secret Service (D-Bus) layered
///   over kernel keyutils for combo persistence.
///
/// The vault does not cache secrets in process memory: every
/// [`SecretsVault::get`] call round-trips through the OS keychain
/// API. Errors from the underlying `keyring::Entry` API are
/// mapped to [`SecretsVaultError::KeychainBackend`], except for
/// `keyring::Error::NoEntry` which maps to
/// [`SecretsVaultError::NoSecretForLane`].
#[cfg(feature = "os-keychain")]
pub struct OsKeychainSecretsVault {
    service_namespace: String,
}

#[cfg(feature = "os-keychain")]
impl OsKeychainSecretsVault {
    /// Construct a vault that maps lane ids onto entries in the
    /// host OS credential store under the supplied service
    /// namespace. Pass [`HANDSHAKE_KEYCHAIN_SERVICE`] for the
    /// default namespace, or a per-install suffix to isolate
    /// multiple Handshake installs on the same host.
    pub fn new(service_namespace: impl Into<String>) -> Self {
        Self {
            service_namespace: service_namespace.into(),
        }
    }

    /// Expose the configured service namespace. Useful for
    /// diagnostics and for tests that need to interrogate the
    /// keychain through the same `keyring::Entry` API.
    pub fn service_namespace(&self) -> &str {
        &self.service_namespace
    }

    /// Build a fresh `keyring::Entry` for the given lane. Each
    /// call materialises a new entry: the underlying credential
    /// builder uses `(service_namespace, lane)` as the identity
    /// pair so repeated calls resolve to the same OS credential.
    fn entry(&self, lane: &str) -> Result<keyring::Entry, SecretsVaultError> {
        keyring::Entry::new(&self.service_namespace, lane)
            .map_err(|err| SecretsVaultError::KeychainBackend(err.to_string()))
    }
}

/// What a refused write means. Windows answers error 8 (not enough memory) when its store of passwords holds
/// no further entry.
#[cfg(feature = "os-keychain")]
fn keychain_write_failure(err: &keyring::Error) -> String {
    #[cfg(windows)]
    if let keyring::Error::PlatformFailure(source) = err {
        let code = source
            .downcast_ref::<keyring::windows::Error>()
            .map(|error| error.0);
        if code == Some(windows_sys::Win32::Foundation::ERROR_NOT_ENOUGH_MEMORY) {
            return "the Windows password store is full (Windows error 8). Remove old entries in Credential \
                    Manager, under Windows Credentials"
                .to_owned();
        }
    }
    err.to_string()
}

#[cfg(feature = "os-keychain")]
impl SecretsVault for OsKeychainSecretsVault {
    fn put(&self, lane: &str, secret: &str) -> Result<(), SecretsVaultError> {
        if lane.trim().is_empty() {
            return Err(SecretsVaultError::EmptyLaneId);
        }
        if secret.is_empty() {
            return Err(SecretsVaultError::EmptySecretValue);
        }
        let entry = self.entry(lane)?;
        // `secret` is borrowed straight into the keychain API; no owned,
        // un-zeroized `String` copy is materialised on the store path.
        entry
            .set_password(secret)
            .map_err(|err| SecretsVaultError::KeychainBackend(keychain_write_failure(&err)))
    }

    fn get(&self, lane: &str) -> Result<Zeroizing<String>, SecretsVaultError> {
        if lane.trim().is_empty() {
            return Err(SecretsVaultError::EmptyLaneId);
        }
        let entry = self.entry(lane)?;
        match entry.get_password() {
            Ok(secret) => Ok(Zeroizing::new(secret)),
            Err(keyring::Error::NoEntry) => {
                Err(SecretsVaultError::NoSecretForLane(lane.to_string()))
            }
            Err(err) => Err(SecretsVaultError::KeychainBackend(err.to_string())),
        }
    }

    fn delete(&self, lane: &str) -> Result<(), SecretsVaultError> {
        if lane.trim().is_empty() {
            return Err(SecretsVaultError::EmptyLaneId);
        }
        let entry = self.entry(lane)?;
        match entry.delete_credential() {
            Ok(()) => Ok(()),
            // Idempotent delete: NoEntry is success-equivalent so
            // callers can safely call delete repeatedly during
            // cleanup or operator-initiated key rotation.
            Err(keyring::Error::NoEntry) => Ok(()),
            Err(err) => Err(SecretsVaultError::KeychainBackend(err.to_string())),
        }
    }

    fn list_lanes(&self) -> Result<Vec<String>, SecretsVaultError> {
        // The OS keychain backends exposed by the `keyring` crate
        // do not provide a portable enumeration API: Windows
        // Credential Manager lacks a per-namespace iterator at
        // this abstraction layer, and the macOS / Linux backends
        // require platform-specific code paths outside the
        // crate's trait surface. Callers that need lane discovery
        // should maintain non-secret lane authority only through the embedded
        // SurrealDB/EventLedger and treat the vault as the secret-value store.
        // No alternate database or file compatibility fallback is supported.
        Ok(Vec::new())
    }
}

use crate::storage::surreal::{
    MemberRecipientCredentialProvisionState as RecipientProvisionState,
    SurrealStorage,
    SurrealStorageError,
};

pub(crate) const MEMBER_ENROLLMENT_RECIPIENT_KEY_ID: &str =
    "member-enrollment-recipient-v1";
pub(crate) const MEMBER_ENROLLMENT_RECIPIENT_PURPOSE: &str = "identity_enrollment";
const MEMBER_ENROLLMENT_RECIPIENT_VAULT_REF: &str =
    "server/member-enrollment-recipient/admission-v1";
const MEMBER_ENROLLMENT_RECIPIENT_VERIFIER_DOMAIN: &[u8] =
    b"handshake-member-enrollment-recipient-admission-v1|";

#[derive(Debug, thiserror::Error)]
pub(crate) enum MemberRecipientCredentialError {
    #[error("recipient credential OS keychain support unavailable")]
    KeychainUnavailable,
    #[error("recipient credential storage identity encoding failed")]
    Encoding(#[from] serde_json::Error),
    #[error("recipient credential purpose lock unavailable")]
    Lock(#[source] std::io::Error),
    #[error("recipient credential provisioning query failed")]
    Storage(#[from] SurrealStorageError),
    #[error("recipient credential vault operation failed")]
    Vault(#[from] SecretsVaultError),
    /// The write is marked as started before it runs, and a started write is never repeated.
    #[error(
        "the key could not be saved. This new database is unfinished and stays unusable: once the cause is \
         solved, move its folder aside and start Handshake again. Cause"
    )]
    SecretWrite(#[source] SecretsVaultError),
    #[error("recipient credential entropy unavailable")]
    Entropy,
    #[error("recipient credential canonical state differs")]
    CanonicalStateMismatch,
    #[error("recipient credential state is unknown; regeneration prohibited")]
    UnknownNoRegeneration,
    #[error("recipient credential secret exists without matching provisioning state")]
    UnboundVaultEntry,
    #[error("recipient credential vault secret has invalid encoding")]
    InvalidSecretEncoding,
    #[error("recipient credential verifier differs")]
    VerifierMismatch,
    #[error("recipient credential write readback differs")]
    VaultReadbackMismatch,
}

pub(crate) struct MemberEnrollmentRecipientCredential {
    secret_hex: Zeroizing<String>,
    verifier_hex: String,
    _purpose_lock: std::fs::File,
}

impl MemberEnrollmentRecipientCredential {
    pub(crate) fn key_id(&self) -> &str {
        MEMBER_ENROLLMENT_RECIPIENT_KEY_ID
    }

    pub(crate) fn verifier_hex(&self) -> &str {
        &self.verifier_hex
    }

    pub(crate) fn with_signin_secret<R>(&self, use_secret: impl FnOnce(&str) -> R) -> R {
        use_secret(self.secret_hex.as_str())
    }
}

#[cfg(feature = "os-keychain")]
fn recipient_credential_verifier(secret: &str) -> Result<String, MemberRecipientCredentialError> {
    use sha2::Digest;
    if secret.len() != 64
        || !secret.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(MemberRecipientCredentialError::InvalidSecretEncoding);
    }
    let mut digest = sha2::Sha256::new();
    digest.update(MEMBER_ENROLLMENT_RECIPIENT_VERIFIER_DOMAIN);
    digest.update(MEMBER_ENROLLMENT_RECIPIENT_KEY_ID.as_bytes());
    digest.update(b"|");
    digest.update(secret.as_bytes());
    Ok(hex::encode(digest.finalize()))
}

#[cfg(feature = "os-keychain")]
fn recipient_vault_secret(
    vault: &OsKeychainSecretsVault,
) -> Result<Option<Zeroizing<String>>, MemberRecipientCredentialError> {
    match vault.get(MEMBER_ENROLLMENT_RECIPIENT_VAULT_REF) {
        Ok(value) => Ok(Some(value)),
        Err(SecretsVaultError::NoSecretForLane(missing))
            if missing == MEMBER_ENROLLMENT_RECIPIENT_VAULT_REF => Ok(None),
        Err(error) => Err(MemberRecipientCredentialError::Vault(error)),
    }
}

#[cfg(feature = "os-keychain")]
fn recipient_credential_vault(
    storage: &SurrealStorage,
) -> Result<(OsKeychainSecretsVault, std::fs::File), MemberRecipientCredentialError> {
    use sha2::Digest;
    let config = storage.config();
    let identity = serde_json::to_vec(&(
        config.path().to_string_lossy(),
        config.namespace(),
        config.database(),
    ))?;
    let installation = hex::encode(sha2::Sha256::digest(identity));
    let storage_parent = config.path().parent().ok_or_else(|| {
        MemberRecipientCredentialError::Lock(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "recipient credential storage parent unavailable",
        ))
    })?;
    let parent = std::fs::canonicalize(storage_parent)
        .map_err(MemberRecipientCredentialError::Lock)?;
    let lock_path = parent.join(format!("member-enrollment-recipient-{installation}.lock"));
    match std::fs::symlink_metadata(&lock_path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(MemberRecipientCredentialError::Lock(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "recipient credential lock must be an ordinary file",
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(MemberRecipientCredentialError::Lock(error)),
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let purpose_lock = options.open(lock_path).map_err(MemberRecipientCredentialError::Lock)?;
    fs2::FileExt::try_lock_exclusive(&purpose_lock)
        .map_err(MemberRecipientCredentialError::Lock)?;
    let vault = OsKeychainSecretsVault::new(
        format!("handshake-member-enrollment-recipient-{installation}"),
    );
    Ok((vault, purpose_lock))
}

#[cfg(feature = "os-keychain")]
async fn bind_recipient_credential(
    storage: &SurrealStorage,
    verifier_hex: &str,
) -> Result<(), MemberRecipientCredentialError> {
    match storage.member_recipient_provision_bind_verified(verifier_hex).await? {
        RecipientProvisionState::Ready { verifier_hex: actual } if actual == verifier_hex => Ok(()),
        _ => Err(MemberRecipientCredentialError::CanonicalStateMismatch),
    }
}

#[cfg(feature = "os-keychain")]
async fn create_reserved_recipient_secret(
    storage: &SurrealStorage,
    vault: &OsKeychainSecretsVault,
) -> Result<(Zeroizing<String>, String), MemberRecipientCredentialError> {
    if recipient_vault_secret(vault)?.is_some() {
        return Err(MemberRecipientCredentialError::UnboundVaultEntry);
    }
    let (secret_hex, verifier_hex) = generate_recipient_secret()?;
    let readback = write_reserved_recipient_secret(storage, vault, secret_hex, &verifier_hex).await?;
    Ok((readback, verifier_hex))
}

#[cfg(feature = "os-keychain")]
fn generate_recipient_secret() -> Result<(Zeroizing<String>, String), MemberRecipientCredentialError> {
    let mut raw = Zeroizing::new([0_u8; 32]);
    getrandom::getrandom(&mut raw[..]).map_err(|_| MemberRecipientCredentialError::Entropy)?;
    let secret_hex = Zeroizing::new(hex::encode(&raw[..]));
    let verifier_hex = recipient_credential_verifier(secret_hex.as_str())?;
    Ok((secret_hex, verifier_hex))
}

#[cfg(feature = "os-keychain")]
async fn write_reserved_recipient_secret(
    storage: &SurrealStorage,
    vault: &OsKeychainSecretsVault,
    secret_hex: Zeroizing<String>,
    verifier_hex: &str,
) -> Result<Zeroizing<String>, MemberRecipientCredentialError> {
    let expected = RecipientProvisionState::Reserved;
    match storage.member_recipient_provision_mark_write_started(&expected, verifier_hex).await? {
        RecipientProvisionState::WriteStarted { verifier_hex: actual }
            if actual == verifier_hex => {}
        _ => return Err(MemberRecipientCredentialError::CanonicalStateMismatch),
    }
    vault
        .put(MEMBER_ENROLLMENT_RECIPIENT_VAULT_REF, secret_hex.as_str())
        .map_err(MemberRecipientCredentialError::SecretWrite)?;
    let readback = recipient_vault_secret(vault)?
        .ok_or(MemberRecipientCredentialError::UnknownNoRegeneration)?;
    let readback_verifier = recipient_credential_verifier(readback.as_str())?;
    let mut difference = 0_u8;
    for (actual, expected) in readback.bytes().zip(secret_hex.bytes()) {
        difference |= actual ^ expected;
    }
    if difference != 0 || readback_verifier != verifier_hex {
        return Err(MemberRecipientCredentialError::VaultReadbackMismatch);
    }
    bind_recipient_credential(storage, verifier_hex).await?;
    Ok(readback)
}

#[cfg(feature = "os-keychain")]
pub(crate) async fn load_member_enrollment_recipient_credential(
    storage: &SurrealStorage,
) -> Result<Arc<MemberEnrollmentRecipientCredential>, MemberRecipientCredentialError> {
    let (vault, purpose_lock) = recipient_credential_vault(storage)?;
    let state = storage.member_recipient_provision_observe().await?;
    let stored = recipient_vault_secret(&vault)?;
    let (secret_hex, verifier_hex) = match (state, stored) {
        (RecipientProvisionState::Absent, None) => {
            match storage.member_recipient_provision_reserve().await? {
                RecipientProvisionState::Reserved => {}
                _ => return Err(MemberRecipientCredentialError::CanonicalStateMismatch),
            }
            create_reserved_recipient_secret(storage, &vault).await?
        }
        (RecipientProvisionState::Reserved, None) => {
            create_reserved_recipient_secret(storage, &vault).await?
        }
        (RecipientProvisionState::Absent | RecipientProvisionState::Reserved, Some(_)) => {
            return Err(MemberRecipientCredentialError::UnboundVaultEntry);
        }
        (RecipientProvisionState::WriteStarted { .. } | RecipientProvisionState::Ready { .. }, None) => {
            return Err(MemberRecipientCredentialError::UnknownNoRegeneration);
        }
        (RecipientProvisionState::WriteStarted { verifier_hex: expected }, Some(secret)) => {
            let actual = recipient_credential_verifier(secret.as_str())?;
            if actual != expected {
                return Err(MemberRecipientCredentialError::VerifierMismatch);
            }
            bind_recipient_credential(storage, &actual).await?;
            (secret, actual)
        }
        (RecipientProvisionState::Ready { verifier_hex: expected }, Some(secret)) => {
            let actual = recipient_credential_verifier(secret.as_str())?;
            if actual != expected {
                return Err(MemberRecipientCredentialError::VerifierMismatch);
            }
            (secret, actual)
        }
    };
    Ok(Arc::new(MemberEnrollmentRecipientCredential {
        secret_hex,
        verifier_hex,
        _purpose_lock: purpose_lock,
    }))
}

#[cfg(not(feature = "os-keychain"))]
pub(crate) async fn load_member_enrollment_recipient_credential(
    _storage: &SurrealStorage,
) -> Result<Arc<MemberEnrollmentRecipientCredential>, MemberRecipientCredentialError> {
    Err(MemberRecipientCredentialError::KeychainUnavailable)
}
