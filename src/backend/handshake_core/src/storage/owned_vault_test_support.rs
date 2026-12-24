// Test-only teardown of the OS-vault entries one test-owned Handshake installation wrote (CX-GIT-003).
//
// The product names its vault entries after the installation: SHA-256 over (store path, namespace,
// database). It writes three kinds (Windows Credential Manager target = `<lane>.<service>`):
//
// * `<session uuid>.handshake-local-accounts-<hash>` (builds before the login stopped writing it, and tests
//   that plant one; `api::authority::delete_session_secret` removes it);
// * `server/member-enrollment-recipient/admission-v1.handshake-member-enrollment-recipient-<hash>`
//   (`model_runtime::cloud::secrets_vault::recipient_credential_vault`);
// * `invitation/identity_enrollment/<operation uuid>.handshake-member-enrollment-invitations-<hash>`
//   (`SurrealStorage::member_invitation_vault_namespace`).
//
// Everything here works on one full installation hash. The caller computes it from a store it created
// itself, so another installation's entries can never match. Nothing matches by a shorter prefix or
// across installations, and secret values are never read.
//
// Compiled into `handshake_core` test support (`storage::tests::owned_vault`) and, through `#[path]`,
// into the native proof fixture (`backend_proof_support`), so both use the same names.

use std::collections::BTreeSet;
use std::path::Path;

use sha2::{Digest, Sha256};

const RECIPIENT_LANE: &str = "server/member-enrollment-recipient/admission-v1";
const INVITATION_LANE_PREFIX: &str = "invitation/identity_enrollment/";

/// One installation, identified by the hash the product puts into its vault names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedVaultInstallation {
    hash: String,
}

impl OwnedVaultInstallation {
    /// `store_path` is the path of an opened store exactly as its storage configuration spells it.
    pub(super) fn new(store_path: &Path, namespace: &str, database: &str) -> Result<Self, String> {
        let path = store_path.to_str().ok_or("non-UTF8 fixture store path")?;
        let identity = serde_json::to_vec(&(path, namespace, database))
            .map_err(|error| format!("serialize owned installation identity: {error}"))?;
        let hash = Sha256::digest(identity)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Ok(Self { hash })
    }

    /// The installation of a backend started with `HANDSHAKE_DATA_DIR=<data_dir>`; `data_dir` must exist.
    /// The product canonicalizes the store path when it opens it (`SurrealStorage::open`), which changes
    /// separators, letter case and short names, so the same has to happen here before hashing.
    pub(super) fn of_data_dir(data_dir: &Path) -> Result<Self, String> {
        let canonical = std::fs::canonicalize(data_dir)
            .map_err(|error| format!("canonicalize owned data directory: {error}"))?;
        // The product keeps the ordinary `C:\...` form; it refuses to open a verbatim path.
        let spelled = canonical.to_str().ok_or("non-UTF8 fixture data path")?;
        let ordinary = spelled.strip_prefix(r"\\?\").unwrap_or(spelled);
        Self::new(
            &Path::new(ordinary).join("handshake-surreal"),
            "handshake",
            "primary",
        )
    }

    /// Every vault target of exactly this installation. A target with an unknown lane is an error, so
    /// nothing unexpected is ever deleted.
    pub fn targets(&self) -> Result<BTreeSet<String>, String> {
        let mut owned = BTreeSet::new();
        for target in os_vault::generic_targets()? {
            match self.classify(&target) {
                Ownership::Foreign => {}
                Ownership::Owned => {
                    owned.insert(target);
                }
                Ownership::Unexpected => {
                    return Err(
                        "owned installation contains unexpected credential target".to_owned()
                    );
                }
            }
        }
        Ok(owned)
    }

    /// Whether the enrollment recipient key, which every started backend writes, is present. A started
    /// backend without it means the computed installation is not the backend's own.
    pub(super) fn has_recipient_key(&self) -> Result<bool, String> {
        Ok(self.targets()?.iter().any(|target| {
            target
                .to_ascii_lowercase()
                .starts_with(&format!("{RECIPIENT_LANE}."))
        }))
    }

    /// Checks this identity against what the product itself left beside the store: it creates
    /// `member-enrollment-recipient-<hash>.lock` there before it writes the recipient key
    /// (`recipient_credential_vault`). A lock with another hash means the names computed here are not
    /// the product's, so finding no entry would not prove a clean vault.
    pub(super) fn verify_recipient_locks(&self, store_parent: &Path) -> Result<(), String> {
        let entries = std::fs::read_dir(store_parent)
            .map_err(|error| format!("read the owned store's parent directory: {error}"))?;
        for entry in entries {
            let name = entry
                .map_err(|error| format!("read the owned store's parent directory: {error}"))?
                .file_name();
            let hash = name
                .to_str()
                .and_then(|name| name.strip_prefix("member-enrollment-recipient-"))
                .and_then(|name| name.strip_suffix(".lock"));
            if hash.is_some_and(|hash| hash != self.hash) {
                return Err("the product used another installation hash for this store".to_owned());
            }
        }
        Ok(())
    }

    /// Credential Manager compares target names without case; every name here is ASCII.
    fn classify(&self, target: &str) -> Ownership {
        let folded = target.to_ascii_lowercase();
        let lane = |service: &str| folded.strip_suffix(&format!(".{service}-{}", self.hash));
        let expected = if let Some(session) = lane("handshake-local-accounts") {
            is_uuid(session)
        } else if let Some(recipient) = lane("handshake-member-enrollment-recipient") {
            recipient == RECIPIENT_LANE
        } else if let Some(invitation) = lane("handshake-member-enrollment-invitations") {
            invitation
                .strip_prefix(INVITATION_LANE_PREFIX)
                .is_some_and(is_uuid)
        } else {
            return Ownership::Foreign;
        };
        if expected && folded == target {
            Ownership::Owned
        } else {
            Ownership::Unexpected
        }
    }
}

/// Private teardown authority. Cloning the read-only installation never copies this witness.
pub(super) struct FreshVault {
    installation: OwnedVaultInstallation,
    store: std::path::PathBuf,
    finished: std::sync::atomic::AtomicBool,
}

impl FreshVault {
    pub(super) fn before_open(
        store: &Path,
        installation: OwnedVaultInstallation,
    ) -> Result<Self, String> {
        let parent = store.parent().ok_or("missing fixture parent")?;
        if std::fs::read_dir(parent)
            .map_err(|error| format!("inspect fresh fixture directory: {error}"))?
            .next()
            .is_some()
        {
            return Err("fixture data directory is not empty".into());
        }
        Self::require_empty(&installation.targets()?)?;
        Ok(Self {
            installation,
            store: store.to_path_buf(),
            finished: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn require_empty(targets: &BTreeSet<String>) -> Result<(), String> {
        if targets.is_empty() {
            Ok(())
        } else {
            Err("fixture installation already contains vault entries".into())
        }
    }

    pub(super) fn verify(
        &self,
        store: &Path,
        installation: &OwnedVaultInstallation,
    ) -> Result<(), String> {
        if store != self.store || installation != &self.installation {
            return Err("opened store differs from the pre-start vault witness".into());
        }
        for path in [store, store.parent().ok_or("missing fixture parent")?] {
            let metadata = std::fs::symlink_metadata(path)
                .map_err(|error| format!("inspect owned fixture path: {error}"))?;
            if !metadata.is_dir() || reparse(&metadata) {
                return Err("unsafe fixture store boundary".into());
            }
        }
        self.installation
            .verify_recipient_locks(store.parent().ok_or("missing fixture parent")?)
    }

    pub(super) fn finish_after_close(&self) -> Result<(), String> {
        use std::sync::atomic::Ordering;
        if self.finished.load(Ordering::Acquire) {
            return Ok(());
        }
        let targets = self.installation.targets()?;
        if targets.iter().any(|name| name.starts_with(RECIPIENT_LANE)) {
            let lock = self
                .store
                .parent()
                .ok_or("missing fixture parent")?
                .join(format!(
                    "member-enrollment-recipient-{}.lock",
                    self.installation.hash
                ));
            let metadata = std::fs::symlink_metadata(lock)
                .map_err(|error| format!("verify owned recipient lock: {error}"))?;
            if !metadata.is_file() || reparse(&metadata) {
                return Err("invalid owned recipient lock".into());
            }
        }
        for target in targets {
            os_vault::delete(&target)?;
        }
        if !self.installation.targets()?.is_empty() {
            return Err("fixture vault cleanup remains unverified".into());
        }
        self.finished.store(true, Ordering::Release);
        Ok(())
    }
}

fn reparse(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

#[derive(Debug, PartialEq, Eq)]
enum Ownership {
    Foreign,
    Owned,
    Unexpected,
}

fn is_uuid(value: &str) -> bool {
    uuid::Uuid::parse_str(value).is_ok_and(|id| id.to_string() == value)
}

#[cfg(windows)]
mod os_vault {
    const CRED_TYPE_GENERIC: u32 = 1;
    const ERROR_NOT_FOUND: i32 = 1168;

    #[repr(C)]
    struct CredentialPrefix {
        flags: u32,
        kind: u32,
        target_name: *const u16,
    }

    #[link(name = "Advapi32")]
    unsafe extern "system" {
        fn CredEnumerateW(
            filter: *const u16,
            flags: u32,
            count: *mut u32,
            credentials: *mut *mut *mut CredentialPrefix,
        ) -> i32;
        fn CredDeleteW(target: *const u16, kind: u32, flags: u32) -> i32;
        fn CredFree(buffer: *mut std::ffi::c_void);
    }

    #[link(name = "Kernel32")]
    unsafe extern "system" {
        fn lstrlenW(string: *const u16) -> i32;
    }

    /// The names of all generic credentials. This only enumerates; credential blobs are never read.
    pub(super) fn generic_targets() -> Result<Vec<String>, String> {
        let mut count = 0;
        let mut credentials = std::ptr::null_mut();
        // SAFETY: both out-pointers are valid; a null filter enumerates the current user's set.
        if unsafe { CredEnumerateW(std::ptr::null(), 0, &mut count, &mut credentials) } == 0 {
            let error = std::io::Error::last_os_error();
            return if error.raw_os_error() == Some(ERROR_NOT_FOUND) {
                Ok(Vec::new())
            } else {
                Err(format!("enumerate owned vault targets: {error}"))
            };
        }
        let names = (0..count as usize)
            .filter_map(|index| {
                // SAFETY: the OS returned `count` credential pointers, valid until CredFree.
                let credential = unsafe { (*credentials.add(index)).as_ref() }?;
                if credential.kind != CRED_TYPE_GENERIC || credential.target_name.is_null() {
                    return None;
                }
                // SAFETY: target_name is a NUL-terminated string owned by the OS until CredFree.
                let name = unsafe {
                    let length = lstrlenW(credential.target_name);
                    std::slice::from_raw_parts(
                        credential.target_name,
                        usize::try_from(length).unwrap_or(0),
                    )
                };
                // A name that is not UTF-16 cannot be one of ours, which are ASCII.
                String::from_utf16(name).ok()
            })
            .collect();
        // SAFETY: the buffer came from CredEnumerateW and is not used after this.
        unsafe { CredFree(credentials.cast()) };
        Ok(names)
    }

    pub(super) fn delete(target: &str) -> Result<(), String> {
        use std::os::windows::ffi::OsStrExt;
        let wide = std::ffi::OsStr::new(target)
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        // SAFETY: `wide` is NUL-terminated and outlives the call.
        if unsafe { CredDeleteW(wide.as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_NOT_FOUND) {
                return Err(format!("delete exact owned vault target: {error}"));
            }
        }
        Ok(())
    }
}

#[cfg(not(windows))]
mod os_vault {
    pub(super) fn generic_targets() -> Result<Vec<String>, String> {
        Err("owned OS-vault enumeration is not implemented on this platform".to_owned())
    }

    pub(super) fn delete(_target: &str) -> Result<(), String> {
        Err("owned OS-vault deletion is not implemented on this platform".to_owned())
    }
}
