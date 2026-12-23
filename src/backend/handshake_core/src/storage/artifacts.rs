use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
#[cfg(windows)]
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

use crate::ace::ArtifactHandle;

use super::EntityRef;

const HANDSHAKE_DIR: &str = ".handshake";
const ARTIFACTS_DIR: &str = "artifacts";
pub(crate) const ARTIFACT_MANIFEST_FILENAME: &str = "artifact.json";
/// Lies in `.handshake`. It has no content and stays there: only its open handle is the lock.
#[cfg(windows)]
const ARTIFACT_STORE_LOCK: &str = "artifact-store.lock";
/// How long a write waits for the lock, or for a folder that another write is just giving up.
#[cfg(windows)]
const ARTIFACT_STORE_WAIT: Duration = Duration::from_secs(5);
#[cfg(windows)]
const ARTIFACT_STORE_POLL: Duration = Duration::from_millis(10);
/// The documented default of tokio. No product runtime sets another name.
#[cfg(windows)]
const RUNTIME_THREAD_NAME: &str = "tokio-rt-worker";

#[derive(Debug, Error)]
pub enum ArtifactError {
    #[error("workspace root resolve failed: {0}")]
    WorkspaceRootResolve(String),
    #[error("invalid relative path: {path}")]
    InvalidRelPath { path: String },
    #[error("path traversal blocked: {path}")]
    PathTraversalBlocked { path: String },
    #[error("write blocked: target escapes root: {path}")]
    RootEscape { path: String },
    #[error(
        "missing retention_ttl_days for high-sensitivity artifact: artifact_id={artifact_id} kind={kind:?}"
    )]
    MissingRetentionTtlDays {
        artifact_id: Uuid,
        kind: ArtifactPayloadKind,
    },
    #[error("invalid sha256 hex: {field}")]
    InvalidSha256Hex { field: String },
    #[error("content hash mismatch")]
    ContentHashMismatch,
    #[error("persisted artifact manifest binding mismatch")]
    ManifestBindingMismatch,
    #[error("artifact publication custody unavailable: {0}")]
    PublicationCustody(String),
    #[error("payload exceeds the ingest size limit: limit={limit_bytes} observed>={observed_bytes}")]
    SizeLimitExceeded { limit_bytes: u64, observed_bytes: u64 },
    #[error("payload stream failed: {0}")]
    Stream(String),
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArtifactLayer {
    #[serde(rename = "L1")]
    L1,
    #[serde(rename = "L2")]
    L2,
    #[serde(rename = "L3")]
    L3,
    #[serde(rename = "L4")]
    L4,
}

impl ArtifactLayer {
    pub fn as_str(&self) -> &'static str {
        match self {
            ArtifactLayer::L1 => "L1",
            ArtifactLayer::L2 => "L2",
            ArtifactLayer::L3 => "L3",
            ArtifactLayer::L4 => "L4",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactPayloadKind {
    File,
    ToolOutput,
    Transcript,
    DatasetSlice,
    PromptPayload,
    Report,
    Bundle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactClassification {
    Low,
    Medium,
    High,
}

/// Spec 2.3.10.6 minimum schema (+ optional hash_basis fields for deterministic validation).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactManifest {
    pub artifact_id: Uuid,
    pub layer: ArtifactLayer,
    pub kind: ArtifactPayloadKind,
    pub mime: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename_hint: Option<String>,
    pub created_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by_job_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_entity_refs: Vec<EntityRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_artifact_refs: Vec<ArtifactHandle>,
    pub content_hash: String,
    pub size_bytes: u64,
    pub classification: ArtifactClassification,
    pub exportable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retention_ttl_days: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned: Option<bool>,
    /// Optional but recommended for directory artifacts to enable deterministic content_hash
    /// validation (hash basis and explicit excludes).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash_basis: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hash_exclude_paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleIndexEntry {
    pub path: String,
    pub content_hash: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct ArtifactWriteEntry {
    pub rel_path: String,
    pub bytes: Vec<u8>,
}

/// Storage integrity only. The producer must establish the durable protected-resource
/// and workspace binding before publishing a resolvable reference.
pub(crate) struct PersistedFileArtifact {
    manifest: ArtifactManifest,
}

pub(crate) struct ArtifactPublicationResources {
    operation_id: Uuid,
    workspace_root: PathBuf,
    inventory: Mutex<ArtifactPublicationFilesystemInventory>,
}

struct ArtifactPublicationFilesystemInventory {
    admission_frozen: bool,
    active_io: usize,
    intended: Vec<PathBuf>,
    closed: Option<ArtifactPublicationPhysicalClosure>,
    #[cfg(windows)]
    native: native_artifact_custody::Custody,
}

struct ArtifactPublicationPhysicalClosure {
    committed: bool,
}

pub(crate) struct ArtifactPublicationOwnedClosure {
    resources: Arc<ArtifactPublicationResources>,
    committed: bool,
}

impl ArtifactPublicationOwnedClosure {
    pub(crate) fn matches_terminal(
        &self,
        terminal: &crate::storage::surreal::ArtifactPublicationCanonicalTerminalForOwner,
    ) -> bool {
        let committed = matches!(terminal.decision(),
            crate::storage::surreal::ArtifactPublicationCanonicalDecision::Commit);
        terminal.operation_id() == self.resources.operation_id
            && terminal.matches_resources(&self.resources)
            && self.committed == committed
            && self.resources.inventory.lock().is_ok_and(|inventory| {
                inventory.closed.as_ref().is_some_and(|closed| {
                    closed.committed == committed && inventory.active_io == 0
                        && inventory.admission_frozen
                })
            })
    }
}

impl ArtifactPublicationResources {
    /// Attaching the original operation owner performs no filesystem effects.
    pub(crate) fn new(operation_id: Uuid, workspace_root: PathBuf) -> Self {
        Self {
            operation_id,
            workspace_root,
            inventory: Mutex::new(ArtifactPublicationFilesystemInventory {
                admission_frozen: false,
                active_io: 0,
                intended: Vec::new(),
                closed: None,
                #[cfg(windows)]
                native: native_artifact_custody::Custody::new(),
            }),
        }
    }

    pub(crate) fn close_after_canonical_terminal(
        self: &Arc<Self>,
        terminal: &crate::storage::surreal::ArtifactPublicationCanonicalTerminalForOwner,
    ) -> Result<ArtifactPublicationOwnedClosure, ArtifactError> {
        if terminal.operation_id() != self.operation_id || !terminal.matches_resources(self) {
            return Err(ArtifactError::PublicationCustody("foreign canonical terminal".into()));
        }
        self.freeze_admission()?;
        let committed = matches!(terminal.decision(),
            crate::storage::surreal::ArtifactPublicationCanonicalDecision::Commit);
        let mut inventory = self.inventory.lock().map_err(|_| {
            ArtifactError::PublicationCustody("owner inventory poisoned".into())
        })?;
        if let Some(closed) = inventory.closed.as_ref() {
            if closed.committed != committed {
                return Err(ArtifactError::PublicationCustody("conflicting canonical terminal decision".into()));
            }
            return Ok(ArtifactPublicationOwnedClosure {
                resources: Arc::clone(self),
                committed,
            });
        }
        #[cfg(windows)]
        {
            inventory.native.close(committed)?;
            inventory.closed = Some(ArtifactPublicationPhysicalClosure { committed });
            return Ok(ArtifactPublicationOwnedClosure { resources: Arc::clone(self), committed });
        }
        #[cfg(not(windows))]
        Err(ArtifactError::PublicationCustody(
            "native physical closure has not been established".into(),
        ))
    }

    pub(crate) fn persist_file_artifact_owned(
        &self,
        manifest: &ArtifactManifest,
        payload: &[u8],
    ) -> Result<PersistedFileArtifact, ArtifactError> {
        self.with_owned_io(artifact_root_dir(&self.workspace_root, manifest.layer, manifest.artifact_id),
            |inventory| {
                #[cfg(windows)]
                { inventory.native.persist(&self.workspace_root, manifest, payload) }
                #[cfg(not(windows))]
                { let _ = (inventory, payload); Err(ArtifactError::PublicationCustody("native custody unsupported on this target".into())) }
            })
    }

    pub(crate) fn read_persisted_file_artifact_owned(
        &self,
        layer: ArtifactLayer,
        id: Uuid,
    ) -> Result<PersistedFileArtifact, ArtifactError> {
        self.with_owned_io(artifact_root_dir(&self.workspace_root, layer, id), |inventory| {
            #[cfg(windows)]
            { inventory.native.read(&self.workspace_root, layer, id) }
            #[cfg(not(windows))]
            { let _ = inventory; Err(ArtifactError::PublicationCustody("native custody unsupported on this target".into())) }
        })
    }

    pub(crate) fn read_file_artifact_payload_owned(
        &self,
        layer: ArtifactLayer,
        id: Uuid,
    ) -> Result<(PersistedFileArtifact, Vec<u8>), ArtifactError> {
        self.with_owned_io(artifact_root_dir(&self.workspace_root, layer, id), |inventory| {
            #[cfg(windows)]
            { inventory.native.read_payload(&self.workspace_root, layer, id) }
            #[cfg(not(windows))]
            { let _ = inventory; Err(ArtifactError::PublicationCustody("native custody unsupported on this target".into())) }
        })
    }

    fn with_owned_io<T>(&self, target: PathBuf, operation: impl FnOnce(&mut ArtifactPublicationFilesystemInventory) -> Result<T, ArtifactError>) -> Result<T, ArtifactError> {
        let mut inventory = self.inventory.lock().map_err(|_| {
            ArtifactError::PublicationCustody("owner inventory poisoned".into())
        })?;
        if inventory.admission_frozen {
            return Err(ArtifactError::PublicationCustody("owner admission frozen".into()));
        }
        let active_io = inventory.active_io.checked_add(1).ok_or_else(|| {
            ArtifactError::PublicationCustody("owner I/O count exhausted".into())
        })?;
        inventory.intended.push(target);
        inventory.active_io = active_io;
        let result = operation(&mut inventory);
        inventory.active_io -= 1;
        if result.is_err() { inventory.admission_frozen = true; }
        result
    }

    fn freeze_admission(&self) -> Result<(), ArtifactError> {
        let mut inventory = self.inventory.lock().map_err(|_| {
            ArtifactError::PublicationCustody("owner inventory poisoned".into())
        })?;
        inventory.admission_frozen = true;
        if inventory.active_io != 0 {
            return Err(ArtifactError::PublicationCustody("owner I/O remains in flight".into()));
        }
        Ok(())
    }
}

#[cfg(windows)]
mod native_artifact_custody {
    use super::*;
    use std::ffi::OsStr;
    use std::io::{Read, Seek, SeekFrom};
    use std::mem::{size_of, ManuallyDrop};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{
        NtCreateFile, NtSetInformationFile, FileRenameInformation, FileRenameInformationEx,
        FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_IF,
        FILE_OPEN_REPARSE_POINT, FILE_RENAME_INFORMATION, FILE_RENAME_INFORMATION_0,
        FILE_RENAME_POSIX_SEMANTICS, FILE_RENAME_REPLACE_IF_EXISTS, FILE_SYNCHRONOUS_IO_NONALERT,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, RtlNtStatusToDosError, ERROR_DIR_NOT_EMPTY,
        ERROR_SHARING_VIOLATION, HANDLE, OBJ_CASE_INSENSITIVE, STATUS_DELETE_PENDING,
        STATUS_FILE_IS_A_DIRECTORY, STATUS_INVALID_INFO_CLASS, STATUS_INVALID_PARAMETER,
        STATUS_NOT_SUPPORTED, STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_NOT_FOUND,
        STATUS_SHARING_VIOLATION, UNICODE_STRING,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FlushFileBuffers, GetFileInformationByHandleEx, SetFileInformationByHandle,
        FileAttributeTagInfo, FileDispositionInfo, FileIdInfo, FileStandardInfo, DELETE,
        FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_ATTRIBUTE_TAG_INFO, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
        FILE_READ_DATA, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO, FILE_WRITE_DATA,
        OPEN_EXISTING, SYNCHRONIZE,
    };
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
    use windows_sys::Win32::System::WindowsProgramming::FILE_CREATED;

    struct Held {
        raw: usize,
        relative: PathBuf,
        identity: (u64, [u8; 16]),
        folder: bool,
        created: bool,
        delete_pending: bool,
    }

    // Raw handles intentionally have no Drop closer. The operation inventory survives
    // errors in its Parent-owned Arc until explicit canonical terminal closure.
    pub(super) struct Custody {
        held: Vec<Held>,
        intended: Vec<PathBuf>,
        root: Option<PathBuf>,
        root_index: Option<usize>,
        /// The lock of the artifact store while this operation publishes or removes.
        lock: Option<OwnedHandle>,
        /// This operation created something, so a rollback has something to clean up.
        wrote: bool,
        close_failed: bool,
        legacy_uncertain: bool,
        legacy_owned: bool,
    }

    fn failure(message: impl Into<String>) -> ArtifactError {
        ArtifactError::PublicationCustody(message.into())
    }

    fn win_error(operation: &str) -> ArtifactError {
        failure(format!("{operation}: win32={}", unsafe { GetLastError() }))
    }

    /// A taken name and a missing object reach the caller as I/O errors of that kind.
    fn nt_error(operation: &str, status: i32) -> ArtifactError {
        let code = unsafe { RtlNtStatusToDosError(status) };
        let kind = io::Error::from_raw_os_error(code as i32).kind();
        match kind {
            io::ErrorKind::AlreadyExists | io::ErrorKind::NotFound =>
                ArtifactError::Io(io::Error::new(kind, format!("{operation}: win32={code}"))),
            _ => failure(format!("{operation}: win32={code} status={status:#x}")),
        }
    }

    fn still_in_use(path: &Path) -> ArtifactError {
        failure(format!("{} is still in use by another artifact write or another program after {} seconds",
            path.display(), ARTIFACT_STORE_WAIT.as_secs()))
    }

    /// Another holder that asks for deletion, or an object that is just being removed.
    fn in_use(status: i32) -> bool {
        matches!(status, STATUS_SHARING_VIOLATION | STATUS_DELETE_PENDING)
    }

    /// One step of a bounded wait; false when the time is over.
    fn wait_step(deadline: Instant) -> bool {
        if Instant::now() >= deadline { return false; }
        // A cancelled upload may have left handles behind.
        let _ = recover_retained_legacy_physical_inventories();
        pause();
        true
    }

    /// Sleeps for one step. Many callers write from async code. There a worker thread of the
    /// runtime first passes its other tasks to another thread, so that only the waiting task waits.
    fn pause() {
        let sleep = || std::thread::sleep(ARTIFACT_STORE_POLL);
        // `block_in_place` panics inside a LocalSet, as `main` uses one. That runs on a thread that
        // the runtime did not start, so the thread name tells them apart. Such a thread just sleeps.
        // Threads of the blocking pool carry the same name: a LocalSet driven by `block_on` on one of
        // them would still panic here. Nothing in this crate does that today.
        let worker = std::thread::current().name() == Some(RUNTIME_THREAD_NAME)
            && tokio::runtime::Handle::try_current().is_ok_and(|runtime|
                runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread);
        if worker { tokio::task::block_in_place(sleep) } else { sleep() }
    }

    fn open_folder(path: &Path, access: u32) -> Result<HANDLE, u32> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let handle = unsafe { CreateFileW(wide.as_ptr(), access, FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(), OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut()) };
        if handle.is_null() || handle as isize == -1 {
            return Err(unsafe { GetLastError() });
        }
        Ok(handle)
    }

    /// Marks the object for deletion when its handle closes, or takes the mark back.
    fn set_delete(handle: HANDLE, delete: bool) -> Result<(), u32> {
        let disposition = FILE_DISPOSITION_INFO { DeleteFile: delete };
        if unsafe { SetFileInformationByHandle(handle, FileDispositionInfo,
            (&disposition as *const FILE_DISPOSITION_INFO).cast(), size_of::<FILE_DISPOSITION_INFO>() as u32) } == 0 {
            return Err(unsafe { GetLastError() });
        }
        Ok(())
    }

    /// Renames within the folder of the object, through its own handle: a simple name and no
    /// RootDirectory, so no folder is opened again. Without `replace` a taken name is refused.
    /// With `replace` the old file stays until the new one has its name; readers that share
    /// deletion do not stop it. File systems without that form get the plain replacement.
    fn nt_rename(handle: HANDLE, name: &OsStr, replace: bool) -> Result<i32, ArtifactError> {
        let wide: Vec<u16> = name.encode_wide().collect();
        if wide.is_empty() || wide.contains(&0) { return Err(failure("invalid publication name")); }
        let name_bytes = wide.len().checked_mul(2).and_then(|value| u32::try_from(value).ok())
            .ok_or_else(|| failure("publication name too long"))?;
        let buffer_bytes = size_of::<FILE_RENAME_INFORMATION>().checked_add(name_bytes as usize)
            .ok_or_else(|| failure("publication buffer too large"))?;
        let buffer_length = u32::try_from(buffer_bytes).map_err(|_| failure("publication buffer too large"))?;
        // Aligned storage includes the variable UTF-16 name tail.
        let mut buffer = vec![0u64; buffer_bytes.div_ceil(size_of::<u64>())];
        let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
        let rename = |flags: u32, class: i32| {
            let mut status = IO_STATUS_BLOCK::default();
            unsafe {
                std::ptr::write(info, FILE_RENAME_INFORMATION {
                    Anonymous: FILE_RENAME_INFORMATION_0 { Flags: flags },
                    RootDirectory: std::ptr::null_mut(),
                    FileNameLength: name_bytes,
                    FileName: [0],
                });
                std::ptr::copy_nonoverlapping(wide.as_ptr(),
                    std::ptr::addr_of_mut!((*info).FileName).cast::<u16>(), wide.len());
                NtSetInformationFile(handle, &mut status, info.cast(), buffer_length, class)
            }
        };
        if replace {
            let status = rename(FILE_RENAME_REPLACE_IF_EXISTS | FILE_RENAME_POSIX_SEMANTICS, FileRenameInformationEx);
            if !matches!(status, STATUS_INVALID_PARAMETER | STATUS_NOT_SUPPORTED | STATUS_INVALID_INFO_CLASS) {
                return Ok(status);
            }
        }
        // In this form the first byte is ReplaceIfExists.
        Ok(rename(u32::from(replace), FileRenameInformation))
    }

    /// The `.handshake` folder of the artifact store that `relative` lies in.
    fn store_folder(relative: &Path) -> Option<&Path> {
        relative.ancestors()
            .find(|path| path.file_name().is_some_and(|name| name == ARTIFACTS_DIR)
                && path.parent().and_then(Path::file_name).is_some_and(|name| name == HANDSHAKE_DIR))
            .and_then(Path::parent)
    }

    /// The folder of one artifact, or a folder in it. `.handshake`, `artifacts` and the layers
    /// are shared by all writers and are never removed.
    fn is_artifact_folder(relative: &Path) -> bool {
        relative.is_relative() && store_folder(relative)
            .and_then(|store| relative.strip_prefix(store).ok())
            .is_some_and(|rest| rest.components().count() >= 3)
    }

    impl Custody {
        pub(super) fn new() -> Self {
            Self { held: Vec::new(), intended: Vec::new(), root: None, root_index: None, lock: None,
                wrote: false, close_failed: false, legacy_uncertain: false, legacy_owned: false }
        }

        pub(super) fn new_legacy() -> Self {
            let mut custody = Self::new();
            custody.legacy_owned = true;
            custody
        }

        fn attributes(raw: usize) -> Result<u32, ArtifactError> {
            let mut tag = FILE_ATTRIBUTE_TAG_INFO::default();
            if unsafe { GetFileInformationByHandleEx(raw as HANDLE, FileAttributeTagInfo,
                (&mut tag as *mut FILE_ATTRIBUTE_TAG_INFO).cast(), size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32) } == 0 {
                return Err(win_error("query reparse identity"));
            }
            Ok(tag.FileAttributes)
        }

        fn identity(raw: usize) -> Result<(u64, [u8; 16]), ArtifactError> {
            if Self::attributes(raw)? & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(failure("reparse object is not admitted for artifact custody"));
            }
            let mut id = FILE_ID_INFO::default();
            if unsafe { GetFileInformationByHandleEx(raw as HANDLE, FileIdInfo,
                (&mut id as *mut FILE_ID_INFO).cast(), size_of::<FILE_ID_INFO>() as u32) } == 0 {
                return Err(win_error("query file identity"));
            }
            Ok((id.VolumeSerialNumber, id.FileId.Identifier))
        }

        fn verify(&self, index: usize) -> Result<(), ArtifactError> {
            let entry = &self.held[index];
            if Self::identity(entry.raw)? != entry.identity {
                return Err(failure("held filesystem identity changed"));
            }
            Ok(())
        }

        /// Holds an opened object. A link, or an object without identity, is closed again.
        fn retain(&mut self, handle: HANDLE, relative: PathBuf, folder: bool, created: bool) -> Result<usize, ArtifactError> {
            let identity = match Self::identity(handle as usize) {
                Ok(identity) => identity,
                Err(error) => {
                    if unsafe { CloseHandle(handle) } == 0 { self.close_failed = true; }
                    return Err(failure(format!("{}: {error}", relative.display())));
                }
            };
            self.wrote |= created;
            self.held.push(Held { raw: handle as usize, relative, identity, folder, created, delete_pending: false });
            Ok(self.held.len() - 1)
        }

        fn absolute(&self, relative: &Path) -> Result<PathBuf, ArtifactError> {
            Ok(self.root.as_ref().ok_or_else(|| failure("root not acquired"))?.join(relative))
        }

        /// Holds the root and its parents. Everybody may list the root, stand in it and write in
        /// it, but not rename or remove it. The root handle has a real right, because Windows
        /// leaves a handle with attribute rights only out of the sharing check. Writers exclude
        /// each other through [`Self::with_store_lock`], not through this folder.
        pub(super) fn acquire(&mut self, root: &Path) -> Result<(), ArtifactError> {
            if self.legacy_uncertain { return Err(failure("legacy physical custody is frozen for reconciliation")); }
            if self.close_failed { return Err(failure("native close outcome requires reconciliation")); }
            if let Some(held_root) = &self.root {
                if held_root != root { return Err(failure("operation root changed")); }
                return self.verify(self.root_index.ok_or_else(|| failure("root acquisition incomplete"))?);
            }
            if !root.is_absolute() || root.components().any(|part| matches!(part, Component::ParentDir | Component::CurDir)) {
                return Err(failure("managed root must be absolute without traversal"));
            }
            self.root = Some(root.to_path_buf());
            let deadline = Instant::now() + ARTIFACT_STORE_WAIT;
            let mut ancestors: Vec<_> = root.ancestors().collect();
            ancestors.reverse();
            for path in ancestors {
                self.intended.push(path.to_path_buf());
                let attributes = FILE_READ_ATTRIBUTES | SYNCHRONIZE;
                let opened = if path == root {
                    loop {
                        match open_folder(path, attributes | FILE_ADD_FILE | FILE_ADD_SUBDIRECTORY) {
                            Err(ERROR_SHARING_VIOLATION) if wait_step(deadline) => {}
                            Err(ERROR_SHARING_VIOLATION) => return Err(still_in_use(path)),
                            opened => break opened,
                        }
                    }
                } else {
                    // Without the list right the held folder below protects this one.
                    open_folder(path, attributes | FILE_LIST_DIRECTORY).or_else(|_| open_folder(path, attributes))
                };
                let handle = opened.map_err(|code| failure(format!("open {}: win32={code}", path.display())))?;
                let index = self.retain(handle, path.to_path_buf(), true, false)?;
                if path == root { self.root_index = Some(index); }
            }
            Ok(())
        }

        /// Opens or creates one object relative to the held handle of its folder, and holds it.
        /// Folders are shared for reading and writing, never for deletion, and are never opened
        /// here with the right to delete them: any number of writers can hold them together.
        /// Files share nothing.
        fn open_relative(&mut self, relative: &Path, directory: bool, disposition: u32) -> Result<usize, ArtifactError> {
            if relative.as_os_str().is_empty() {
                return self.root_index.ok_or_else(|| failure("root not acquired"));
            }
            // A creation must fail on a taken name, also on one that is held here.
            if disposition != FILE_CREATE {
                if let Some(index) = self.held.iter().position(|item| item.folder == directory && item.relative == relative) {
                    self.verify(index)?;
                    return Ok(index);
                }
            }
            if relative.components().any(|part| !matches!(part, Component::Normal(_))) {
                return Err(failure("non-relative artifact component"));
            }
            let parent = relative.parent().unwrap_or_else(|| Path::new(""));
            let parent_index = self.open_relative(parent, true, if disposition == FILE_OPEN { FILE_OPEN } else { FILE_OPEN_IF })?;
            self.verify(parent_index)?;
            let parent_raw = self.held[parent_index].raw as HANDLE;
            let name = relative.file_name().ok_or_else(|| failure("missing relative component"))?;
            let units = name.encode_wide().count();
            if units > usize::from(u16::MAX / 2) || name.encode_wide().any(|unit| unit == 0) {
                return Err(failure("invalid native artifact name"));
            }
            self.intended.push(relative.to_path_buf());
            let (access, share, kind) = if directory {
                (FILE_ADD_FILE | FILE_ADD_SUBDIRECTORY, FILE_SHARE_READ | FILE_SHARE_WRITE, FILE_DIRECTORY_FILE)
            } else {
                (DELETE | FILE_READ_DATA | FILE_WRITE_DATA, 0, FILE_NON_DIRECTORY_FILE)
            };
            let deadline = Instant::now() + ARTIFACT_STORE_WAIT;
            loop {
                let (status, handle, information) = Self::nt_open_child(parent_raw, name,
                    FILE_READ_ATTRIBUTES | SYNCHRONIZE | access, share, disposition,
                    kind | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT);
                if status >= 0 {
                    return self.retain(handle, relative.to_path_buf(), directory, information == FILE_CREATED as usize);
                }
                // The rollback of another write asks for deletion for a moment. When it has
                // removed the folder, the next step creates it again.
                if directory && in_use(status) {
                    if wait_step(deadline) { continue; }
                    return Err(still_in_use(&self.absolute(relative)?));
                }
                return Err(nt_error(&format!("open {}", relative.display()), status));
            }
        }

        /// Runs `operation` while this process holds the lock of the store that `folder` lies in.
        /// The lock is the open handle of a file that nobody else can open meanwhile; the system
        /// ends it with the process. A folder outside a store has no lock.
        fn with_store_lock<T>(&mut self, folder: &Path,
            operation: impl FnOnce(&mut Self) -> Result<T, ArtifactError>) -> Result<T, ArtifactError> {
            if let Some(store) = store_folder(folder) {
                let lock = self.open_store_lock(store)?;
                self.lock = Some(lock);
            }
            let outcome = operation(self);
            self.lock = None;
            outcome
        }

        fn open_store_lock(&mut self, store: &Path) -> Result<OwnedHandle, ArtifactError> {
            let folder = self.open_relative(store, true, FILE_OPEN_IF)?;
            let folder_raw = self.held[folder].raw as HANDLE;
            let path = self.absolute(&store.join(ARTIFACT_STORE_LOCK))?;
            let foreign = || failure(format!("{} is not the lock file of the artifact store", path.display()));
            let deadline = Instant::now() + ARTIFACT_STORE_WAIT;
            loop {
                let (status, handle, _) = Self::nt_open_child(folder_raw, OsStr::new(ARTIFACT_STORE_LOCK),
                    FILE_READ_ATTRIBUTES | SYNCHRONIZE | FILE_READ_DATA, 0, FILE_OPEN_IF,
                    FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT);
                if status >= 0 {
                    let lock = unsafe { OwnedHandle::from_raw_handle(handle) };
                    let mut standard = FILE_STANDARD_INFO::default();
                    if unsafe { GetFileInformationByHandleEx(handle, FileStandardInfo,
                        (&mut standard as *mut FILE_STANDARD_INFO).cast(), size_of::<FILE_STANDARD_INFO>() as u32) } == 0 {
                        return Err(win_error("query the lock file of the artifact store"));
                    }
                    if standard.NumberOfLinks != 1
                        || Self::attributes(handle as usize)? & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                        return Err(foreign());
                    }
                    return Ok(lock);
                }
                if status == STATUS_FILE_IS_A_DIRECTORY { return Err(foreign()); }
                if !in_use(status) {
                    return Err(nt_error(&format!("open {}", path.display()), status));
                }
                if !wait_step(deadline) { return Err(still_in_use(&path)); }
            }
        }

        fn require_absent(&self, relative: &Path) -> Result<(), ArtifactError> {
            match fs::symlink_metadata(self.absolute(relative)?) {
                Ok(_) => Err(ArtifactError::Io(io::Error::new(io::ErrorKind::AlreadyExists,
                    format!("{} already exists", relative.display())))),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(ArtifactError::Io(error)),
            }
        }

        fn write_created(&mut self, relative: &Path, bytes: &[u8]) -> Result<usize, ArtifactError> {
            let index = self.open_relative(relative, false, FILE_CREATE)?;
            if !self.held[index].created { return Err(failure("artifact create attribution missing")); }
            let mut file = ManuallyDrop::new(unsafe { fs::File::from_raw_handle(self.held[index].raw as _) });
            file.write_all(bytes)?;
            file.sync_all()?;
            self.verify(index)?;
            Ok(index)
        }

        fn write_temp(&mut self, folder: &Path, bytes: &[u8]) -> Result<usize, ArtifactError> {
            self.write_created(&folder.join(format!(".hsk_tmp_{}", Uuid::now_v7())), bytes)
        }

        /// Gives a held temporary file its final name in the same folder.
        fn publish_temp(&mut self, index: usize, target: &Path, replace: bool) -> Result<(), ArtifactError> {
            if self.held[index].relative.parent() != target.parent() || !self.held[index].created {
                return Err(failure("publication must stay in the folder of its own temporary file"));
            }
            self.verify(index)?;
            self.intended.push(target.to_path_buf());
            let name = target.file_name().ok_or_else(|| failure("missing publication filename"))?;
            let status = nt_rename(self.held[index].raw as HANDLE, name, replace)?;
            if status < 0 {
                return Err(nt_error(&format!("publish {}", target.display()), status));
            }
            self.held[index].relative = target.to_path_buf();
            self.verify(index)
        }

        pub(super) fn create_folder(&mut self, folder: &Path) -> Result<(), ArtifactError> {
            self.open_relative(folder, true, FILE_OPEN_IF).map(|_| ())
        }

        /// One file: temporary file, sync, rename. It is closed as soon as it has its name; the
        /// folders on the way to it stay held.
        pub(super) fn write_file(&mut self, target: &Path, bytes: &[u8], overwrite: bool) -> Result<(), ArtifactError> {
            let index = self.write_temp(target.parent().unwrap_or_else(|| Path::new("")), bytes)?;
            if overwrite && fs::symlink_metadata(self.absolute(target)?).is_ok_and(|found| found.is_dir()) {
                return Err(ArtifactError::Io(io::Error::new(io::ErrorKind::AlreadyExists,
                    "target path exists and is a directory")));
            }
            self.publish_temp(index, target, overwrite)?;
            self.close_last(false)
        }

        /// A whole artifact. Its files stay open and closed to everybody else until the custody
        /// closes, so nobody can change the payload before the manifest names its hash.
        pub(super) fn write_artifact(&mut self, folder: &Path, files: &[(PathBuf, &[u8])], manifest: &[u8])
            -> Result<(), ArtifactError> {
            let mut written = Vec::with_capacity(files.len());
            for (relative, bytes) in files {
                let target = folder.join(relative);
                let index = self.write_temp(target.parent().unwrap_or(folder), bytes)?;
                written.push((index, target));
            }
            self.publish_artifact(folder, &written, manifest)
        }

        fn publish_artifact(&mut self, folder: &Path, written: &[(usize, PathBuf)], manifest: &[u8])
            -> Result<(), ArtifactError> {
            let manifest_path = folder.join(ARTIFACT_MANIFEST_FILENAME);
            self.with_store_lock(folder, |custody| {
                for (_, target) in written { custody.require_absent(target)?; }
                custody.require_absent(&manifest_path)?;
                for (index, target) in written { custody.publish_temp(*index, target, false)?; }
                #[cfg(test)]
                custody.fire_publication_hook(super::publication_test_hook::Phase::PayloadPublished, folder, folder);
                let index = custody.write_temp(folder, manifest)?;
                custody.publish_temp(index, &manifest_path, false)
            })
        }

        fn read_bytes(&mut self, relative: &Path) -> Result<Vec<u8>, ArtifactError> {
            let index = self.open_relative(relative, false, FILE_OPEN)?;
            self.verify(index)?;
            let mut file = ManuallyDrop::new(unsafe { fs::File::from_raw_handle(self.held[index].raw as _) });
            file.seek(SeekFrom::Start(0))?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            self.verify(index)?;
            Ok(bytes)
        }

        pub(super) fn legacy_create_stream_file(&mut self, folder: &Path, temp: &Path) -> Result<(), ArtifactError> {
            if !self.legacy_owned { return Err(failure("Parent inventory is not a legacy streaming flight")); }
            self.create_folder(folder)?;
            self.require_absent(&folder.join("payload"))?;
            self.open_relative(temp, false, FILE_CREATE).map(|_| ())
        }

        fn legacy_stream_file(&self, relative: &Path) -> Result<usize, ArtifactError> {
            if !self.legacy_owned { return Err(failure("Parent inventory is not a legacy streaming flight")); }
            let index = self.held.iter().position(|entry| entry.relative == relative)
                .ok_or_else(|| failure("streaming file handle not retained"))?;
            self.verify(index)?;
            Ok(index)
        }

        pub(super) fn legacy_write_stream_chunk(&mut self, relative: &Path, bytes: &[u8]) -> Result<(), ArtifactError> {
            let index = self.legacy_stream_file(relative)?;
            let mut file = ManuallyDrop::new(unsafe { fs::File::from_raw_handle(self.held[index].raw as _) });
            file.write_all(bytes)?;
            self.verify(index)
        }

        pub(super) fn legacy_publish_stream(&mut self, folder: &Path, temp: &Path, manifest: &[u8])
            -> Result<(), ArtifactError> {
            let index = self.legacy_stream_file(temp)?;
            ManuallyDrop::new(unsafe { fs::File::from_raw_handle(self.held[index].raw as _) }).sync_all()?;
            self.publish_artifact(folder, &[(index, folder.join("payload"))], manifest)
        }

        /// Removes one artifact, all of it or nothing: every file is opened for deletion first,
        /// then the manifest is marked before the rest. A link in the folder is removed itself and
        /// never followed. A folder that somebody else still holds stays, empty.
        pub(super) fn remove_artifact(&mut self, folder: &Path) -> Result<(), ArtifactError> {
            match self.open_relative(folder, true, FILE_OPEN) {
                Err(ArtifactError::Io(error)) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                opened => { opened?; }
            }
            self.with_store_lock(folder, |custody| custody.remove_artifact_content(folder))
        }

        fn remove_artifact_content(&mut self, folder: &Path) -> Result<(), ArtifactError> {
            let manifest_path = folder.join(ARTIFACT_MANIFEST_FILENAME);
            let mut files: Vec<OwnedHandle> = Vec::new();
            let mut folders = vec![folder.to_path_buf()];
            let mut next = 0;
            while let Some(current) = folders.get(next).cloned() {
                next += 1;
                let index = self.open_relative(&current, true, FILE_OPEN)?;
                let parent = self.held[index].raw as HANDLE;
                // The held folders cannot be renamed, so this path is the folder of the handle.
                for entry in fs::read_dir(self.absolute(&current)?)? {
                    let entry = entry?;
                    let kind = entry.file_type()?;
                    let name = entry.file_name();
                    let relative = current.join(&name);
                    if kind.is_dir() {
                        folders.push(relative);
                        continue;
                    }
                    let only_files = if kind.is_symlink() { 0 } else { FILE_NON_DIRECTORY_FILE };
                    let (status, handle, _) = Self::nt_open_child(parent, &name,
                        FILE_READ_ATTRIBUTES | SYNCHRONIZE | DELETE, 0, FILE_OPEN,
                        only_files | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT);
                    if status < 0 {
                        return Err(nt_error(&format!("open {} for removal", relative.display()), status));
                    }
                    let file = unsafe { OwnedHandle::from_raw_handle(handle) };
                    if kind.is_symlink() && Self::attributes(handle as usize)? & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
                        return Err(failure(format!("{} changed during removal", relative.display())));
                    }
                    if relative == manifest_path { files.insert(0, file); } else { files.push(file); }
                }
            }
            for (index, file) in files.iter().enumerate() {
                if let Err(code) = set_delete(file.as_raw_handle(), true) {
                    for marked in &files[..index] { let _ = set_delete(marked.as_raw_handle(), false); }
                    return Err(failure(format!("remove a file of {}: win32={code}", folder.display())));
                }
            }
            drop(files);
            // Parents were opened before their children.
            while self.held.last().is_some_and(|entry| entry.folder && entry.relative.starts_with(folder)) {
                self.close_last(true)?;
            }
            Ok(())
        }

        /// Caller validates `name` (one non-empty component without NUL).
        fn nt_open_child(root: HANDLE, name: &OsStr, access: u32, share: u32, disposition: u32,
            options: u32) -> (i32, HANDLE, usize) {
            let mut wide: Vec<u16> = name.encode_wide().collect();
            let length = u16::try_from(wide.len() * 2).unwrap_or(u16::MAX);
            let mut name = UNICODE_STRING { Length: length, MaximumLength: length, Buffer: wide.as_mut_ptr() };
            let attributes = OBJECT_ATTRIBUTES {
                Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
                RootDirectory: root,
                ObjectName: &mut name,
                Attributes: OBJ_CASE_INSENSITIVE,
                SecurityDescriptor: std::ptr::null(),
                SecurityQualityOfService: std::ptr::null(),
            };
            let mut status = IO_STATUS_BLOCK::default();
            let mut handle: HANDLE = std::ptr::null_mut();
            let result = unsafe { NtCreateFile(&mut handle, access, &attributes, &mut status,
                std::ptr::null(), 0, share, disposition, options, std::ptr::null(), 0) };
            (result, handle, status.Information)
        }

        #[cfg(test)]
        fn fire_publication_hook(&self, phase: super::publication_test_hook::Phase, temp: &Path, target: &Path) {
            if let Some(root) = &self.root {
                let parent = match temp.parent() {
                    Some(parent) if !parent.as_os_str().is_empty() => root.join(parent),
                    _ => root.clone(),
                };
                super::publication_test_hook::fire(phase, &super::publication_test_hook::Paths {
                    parent, temp: root.join(temp), final_dir: root.join(target) });
            }
        }

        /// An absent target is the normal case. An existing EMPTY directory is removed through
        /// an exact handle opened relative to the held parent; content, a file, or a reparse
        /// object refuses (NTFS STATUS_DIRECTORY_NOT_EMPTY / identity check) and fails closed.
        fn discard_empty_publication_target(&mut self, parent: HANDLE, final_name: &OsStr)
            -> Result<(), ArtifactError> {
            let (result, handle, _) = Self::nt_open_child(parent, final_name,
                FILE_READ_ATTRIBUTES | SYNCHRONIZE | DELETE, 0, FILE_OPEN,
                FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT);
            let valid = !handle.is_null() && handle as isize != -1;
            if result == STATUS_OBJECT_NAME_NOT_FOUND && !valid {
                return Ok(());
            }
            let exists = |detail: String| ArtifactError::Io(io::Error::new(io::ErrorKind::AlreadyExists,
                format!("export directory exists and is not a removable empty directory: {detail}")));
            if result < 0 || !valid {
                if valid && unsafe { CloseHandle(handle) } == 0 {
                    self.close_failed = true;
                    return Err(win_error("close refused publication target"));
                }
                return Err(exists(format!("status={result:#x}")));
            }
            let outcome = Self::identity(handle as usize).and_then(|_| {
                let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
                if unsafe { SetFileInformationByHandle(handle, FileDispositionInfo,
                    (&disposition as *const FILE_DISPOSITION_INFO).cast(), size_of::<FILE_DISPOSITION_INFO>() as u32) } == 0 {
                    return Err(exists(format!("win32={}", unsafe { GetLastError() })));
                }
                Ok(())
            });
            if unsafe { CloseHandle(handle) } == 0 {
                self.close_failed = true;
                return Err(win_error("close replaced publication target"));
            }
            outcome
        }

        /// Removes the held temporary folder of an export and everything that is held below it,
        /// children first.
        fn discard_publication_temp(&mut self, temp_index: usize) -> Result<(), ArtifactError> {
            while self.held.len() > temp_index {
                self.close_last(true)?;
            }
            Ok(())
        }

        /// LocalFile materialize as ONE whole-directory publication (Master Spec 2.3.10.10:
        /// write temp + fsync + rename). `parent` is held but shared for reading and writing, so
        /// several exports into it can run together. Every entry is created write-once in an
        /// operation-created sibling temp directory that this inventory holds with share 0
        /// (outside rename-into, replace and directory rename are refused), entry handles are
        /// fsynced and closed (NTFS refuses a directory rename while a handle below it is open),
        /// and the held temp directory is renamed to `final_name` by its exact handle, never
        /// replacing a target that appeared meanwhile.
        pub(super) fn legacy_publish_dir(&mut self, parent: &Path, final_name: &OsStr,
            entries: &[(PathBuf, &[u8])]) -> Result<(), ArtifactError> {
            if !self.legacy_owned { return Err(failure("Parent inventory is not a legacy streaming flight")); }
            let mut components = Path::new(final_name).components();
            if !matches!((components.next(), components.next()), (Some(Component::Normal(_)), None))
                || final_name.encode_wide().any(|unit| unit == 0) {
                return Err(failure("publication directory name must be one normal component"));
            }
            let parent_index = self.open_relative(parent, true, FILE_OPEN)?;
            self.verify(parent_index)?;
            let parent_raw = self.held[parent_index].raw as HANDLE;
            self.discard_empty_publication_target(parent_raw, final_name)?;
            let temp_name = std::ffi::OsString::from(format!(".hsk_export_tmp_{}", Uuid::now_v7()));
            let temp = parent.join(&temp_name);
            let target = parent.join(final_name);
            self.intended.push(temp.clone());
            let (result, handle, information) = Self::nt_open_child(parent_raw, &temp_name,
                FILE_READ_ATTRIBUTES | SYNCHRONIZE | DELETE | FILE_ADD_FILE | FILE_ADD_SUBDIRECTORY, 0, FILE_CREATE,
                FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT);
            if result < 0 {
                return Err(nt_error("create publication temp directory", result));
            }
            let temp_index = self.retain(handle, temp.clone(), true, information == FILE_CREATED as usize)?;
            if !self.held[temp_index].created {
                return Err(failure("publication temp directory creation is not owned"));
            }
            let written = (|| -> Result<(), ArtifactError> {
                for (relative, bytes) in entries {
                    self.write_created(&temp.join(relative), bytes)?;
                }
                if unsafe { FlushFileBuffers(self.held[temp_index].raw as HANDLE) } == 0 {
                    return Err(win_error("fsync publication temp directory"));
                }
                #[cfg(test)]
                self.fire_publication_hook(super::publication_test_hook::Phase::EntriesWritten, &temp, &target);
                Ok(())
            })();
            if let Err(error) = written {
                // A failed rollback leaves close_failed set for reconciliation; report the cause.
                let _ = self.discard_publication_temp(temp_index);
                return Err(error);
            }
            while self.held.len() > temp_index + 1 {
                self.close_last(false)?;
            }
            self.verify(temp_index)?;
            #[cfg(test)]
            self.fire_publication_hook(super::publication_test_hook::Phase::BeforePublish, &temp, &target);
            self.intended.push(target.clone());
            let result = nt_rename(self.held[temp_index].raw as HANDLE, final_name, false)?;
            if result < 0 {
                let error = if result == STATUS_OBJECT_NAME_COLLISION {
                    ArtifactError::Io(io::Error::new(io::ErrorKind::AlreadyExists,
                        "export directory appeared during publication"))
                } else {
                    failure(format!("publish whole export directory status={result:#x}"))
                };
                // The temporary folder was closed to everybody else, so its files are our own.
                let reopened = entries.iter().try_for_each(|(relative, _)|
                    self.open_relative(&temp.join(relative), false, FILE_OPEN).map(|_| ()));
                if let Err(cleanup) = reopened.and_then(|()| self.discard_publication_temp(temp_index)) {
                    tracing::warn!(target: "handshake_core::artifacts", error = %cleanup, folder = %temp.display(),
                        "the temporary folder of a refused export stays");
                }
                return Err(error);
            }
            self.held[temp_index].relative = target.clone();
            self.verify(temp_index)?;
            #[cfg(test)]
            self.fire_publication_hook(super::publication_test_hook::Phase::AfterPublish, &temp, &target);
            Ok(())
        }

        pub(super) fn artifact_relative(layer: ArtifactLayer, id: Uuid) -> PathBuf {
            PathBuf::from(HANDSHAKE_DIR).join(ARTIFACTS_DIR).join(layer.as_str()).join(id.to_string())
        }

        /// The lock of the store is free again when this returns. The files and folders stay held
        /// until the decision of the database, so a rollback removes exactly its own files.
        pub(super) fn persist(&mut self, root: &Path, manifest: &ArtifactManifest, payload: &[u8])
            -> Result<PersistedFileArtifact, ArtifactError> {
            self.acquire(root)?;
            check_payload_hash(manifest, payload)?;
            check_retention(manifest)?;
            self.write_artifact(&Self::artifact_relative(manifest.layer, manifest.artifact_id),
                &[(PathBuf::from("payload"), payload)], &serde_json::to_vec_pretty(manifest)?)?;
            let observed = self.read(root, manifest.layer, manifest.artifact_id)?;
            if serde_json::to_vec(observed.manifest())? != serde_json::to_vec(manifest)? {
                return Err(ArtifactError::ManifestBindingMismatch);
            }
            Ok(observed)
        }

        pub(super) fn read(&mut self, root: &Path, layer: ArtifactLayer, id: Uuid)
            -> Result<PersistedFileArtifact, ArtifactError> {
            self.read_payload(root, layer, id).map(|(persisted, _)| persisted)
        }

        pub(super) fn read_payload(&mut self, root: &Path, layer: ArtifactLayer, id: Uuid)
            -> Result<(PersistedFileArtifact, Vec<u8>), ArtifactError> {
            self.acquire(root)?;
            let relative = Self::artifact_relative(layer, id);
            let manifest: ArtifactManifest = serde_json::from_slice(&self.read_bytes(&relative.join(ARTIFACT_MANIFEST_FILENAME))?)?;
            if manifest.artifact_id != id || manifest.layer != layer {
                return Err(ArtifactError::ManifestBindingMismatch);
            }
            let payload = self.read_bytes(&relative.join("payload"))?;
            if sha256_hex(&payload) != manifest.content_hash || payload.len() as u64 != manifest.size_bytes {
                return Err(ArtifactError::ContentHashMismatch);
            }
            Ok((PersistedFileArtifact { manifest }, payload))
        }

        pub(super) fn close(&mut self, committed: bool) -> Result<(), ArtifactError> {
            if self.legacy_uncertain { return Err(failure("legacy physical custody is frozen for reconciliation")); }
            self.close_resources(committed)
        }

        /// With `keep` false the files that this operation created and still holds are removed.
        pub(super) fn close_legacy(&mut self, keep: bool) -> Result<(), ArtifactError> {
            if !self.legacy_owned { return Err(failure("Parent inventory cannot use legacy physical release")); }
            self.close_resources(keep)
        }

        fn close_resources(&mut self, committed: bool) -> Result<(), ArtifactError> {
            self.lock = None;
            if self.close_failed { return Err(failure("native close outcome requires reconciliation")); }
            let rollback = !committed && self.wrote;
            while let Some(entry) = self.held.last() {
                let own = if entry.folder { is_artifact_folder(&entry.relative) } else { entry.created };
                self.close_last(rollback && own)?;
            }
            self.root_index = None;
            Ok(())
        }

        /// Closes the handle that was opened last, so children before their folder. `remove`
        /// deletes a file through this handle. A folder goes only if it is empty and nobody else
        /// holds it.
        fn close_last(&mut self, remove: bool) -> Result<(), ArtifactError> {
            let Some(index) = self.held.len().checked_sub(1) else { return Ok(()); };
            if let Err(error) = self.verify(index) {
                self.close_failed = true;
                return Err(error);
            }
            let raw = self.held[index].raw as HANDLE;
            if remove && !self.held[index].folder && !self.held[index].delete_pending {
                if let Err(code) = set_delete(raw, true) {
                    self.close_failed = true;
                    return Err(failure(format!("delete exact operation-created object: win32={code}")));
                }
                self.held[index].delete_pending = true;
            }
            if unsafe { CloseHandle(raw) } == 0 {
                self.close_failed = true;
                return Err(win_error("close owned artifact handle"));
            }
            if let Some(entry) = self.held.pop() {
                if remove && entry.folder {
                    if let Err(error) = self.remove_empty_folder(&entry) {
                        tracing::warn!(target: "handshake_core::artifacts", %error, "an empty folder stays");
                    }
                }
            }
            Ok(())
        }

        /// Asks for the right to delete only for this moment. A folder that is not empty, that
        /// somebody else holds, or that is gone is an ordinary result.
        fn remove_empty_folder(&self, entry: &Held) -> Result<(), ArtifactError> {
            let parent = entry.relative.parent().unwrap_or_else(|| Path::new(""));
            let parent_index = if parent.as_os_str().is_empty() { self.root_index }
                else { self.held.iter().position(|item| item.folder && item.relative == parent) };
            let (Some(parent_index), Some(name)) = (parent_index, entry.relative.file_name()) else {
                return Err(failure("the parent of the folder is not held"));
            };
            let (status, handle, _) = Self::nt_open_child(self.held[parent_index].raw as HANDLE, name,
                FILE_READ_ATTRIBUTES | SYNCHRONIZE | DELETE, FILE_SHARE_READ | FILE_SHARE_WRITE, FILE_OPEN,
                FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT);
            if in_use(status) || status == STATUS_OBJECT_NAME_NOT_FOUND { return Ok(()); }
            if status < 0 { return Err(nt_error(&format!("open {} for removal", entry.relative.display()), status)); }
            let folder = unsafe { OwnedHandle::from_raw_handle(handle) };
            if Self::identity(handle as usize)? != entry.identity { return Ok(()); }
            match set_delete(folder.as_raw_handle(), true) {
                Ok(()) | Err(ERROR_DIR_NOT_EMPTY) => Ok(()),
                Err(code) => Err(failure(format!("remove {}: win32={code}", entry.relative.display()))),
            }
        }

        pub(super) fn freeze_uncertainty(&mut self) {
            self.legacy_uncertain = true;
        }
    }
}

impl PersistedFileArtifact {
    pub(crate) fn manifest(&self) -> &ArtifactManifest {
        &self.manifest
    }
}

pub(crate) fn read_persisted_file_artifact(
    workspace_root: &Path,
    layer: ArtifactLayer,
    artifact_id: Uuid,
) -> Result<PersistedFileArtifact, ArtifactError> {
    let manifest = read_artifact_manifest(workspace_root, layer, artifact_id)?;
    if manifest.artifact_id != artifact_id || manifest.layer != layer {
        return Err(ArtifactError::ManifestBindingMismatch);
    }
    read_file_artifact_with_manifest(workspace_root, &manifest)?;
    Ok(PersistedFileArtifact { manifest })
}

/// On Windows a write that fails removes the files that it created. Elsewhere partial writes stay.
/// A check that fails after the write leaves the artifact in place on every system.
/// Neither this write nor its returned witness grants resource access.
pub(crate) fn persist_file_artifact(
    workspace_root: &Path,
    manifest: &ArtifactManifest,
    payload_bytes: &[u8],
) -> Result<PersistedFileArtifact, ArtifactError> {
    write_file_artifact(workspace_root, manifest, payload_bytes)?;
    let persisted = read_persisted_file_artifact(
        workspace_root,
        manifest.layer,
        manifest.artifact_id,
    )?;
    if serde_json::to_vec(persisted.manifest())? != serde_json::to_vec(manifest)? {
        return Err(ArtifactError::ManifestBindingMismatch);
    }
    Ok(persisted)
}

/// Environment override for the workspace root the ArtifactStore lives under.
pub const HANDSHAKE_WORKSPACE_ROOT_ENV: &str = "HANDSHAKE_WORKSPACE_ROOT";

/// Resolve the workspace root at RUNTIME, never from a path baked into the binary.
///
/// Order: (1) `HANDSHAKE_WORKSPACE_ROOT`; (2) the nearest ancestor of the current working
/// directory that already contains a `.handshake/` workspace directory; (3) the nearest
/// ancestor that is a git checkout root (`.git` file or directory), which is what development
/// and test processes run inside; (4) a hard error naming the two ways to fix it.
///
/// The previous fallback embedded `CARGO_MANIFEST_DIR` at compile time, so a binary carried the
/// build host's drive and worktree with it: run from another worktree it opened THAT worktree's
/// artifact store, and moved to another disk it pointed at a path that did not exist. Both
/// break the disk-agnostic rule [CX-109B]; a runtime-discovered root cannot.
pub fn resolve_workspace_root() -> Result<PathBuf, ArtifactError> {
    if let Ok(value) = std::env::var(HANDSHAKE_WORKSPACE_ROOT_ENV) {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    let cwd = std::env::current_dir().map_err(|err| {
        ArtifactError::WorkspaceRootResolve(format!(
            "{HANDSHAKE_WORKSPACE_ROOT_ENV} is unset and the current directory is unreadable: {err}"
        ))
    })?;
    if let Some(root) = discover_workspace_root_from(&cwd) {
        return Ok(root);
    }
    Err(ArtifactError::WorkspaceRootResolve(format!(
        "{HANDSHAKE_WORKSPACE_ROOT_ENV} is unset and no ancestor of {} contains a `.handshake/` \
         workspace directory or a git checkout root; set {HANDSHAKE_WORKSPACE_ROOT_ENV} to the \
         workspace that owns `.handshake/artifacts`",
        cwd.display()
    )))
}

/// Runtime workspace-root discovery used by [`resolve_workspace_root`]: the nearest ancestor of
/// `start` (inclusive) holding a `.handshake/` directory wins; failing that, the nearest ancestor
/// that is a git checkout root. Pure function over the filesystem, no environment reads.
pub fn discover_workspace_root_from(start: &Path) -> Option<PathBuf> {
    let mut cursor: Option<&Path> = Some(start);
    while let Some(dir) = cursor {
        if dir.join(HANDSHAKE_DIR).is_dir() {
            return Some(dir.to_path_buf());
        }
        cursor = dir.parent();
    }
    let mut cursor: Option<&Path> = Some(start);
    while let Some(dir) = cursor {
        if dir.join(".git").exists() {
            return Some(dir.to_path_buf());
        }
        cursor = dir.parent();
    }
    None
}

pub fn artifact_store_root(workspace_root: &Path) -> PathBuf {
    workspace_root.join(HANDSHAKE_DIR).join(ARTIFACTS_DIR)
}

pub fn artifact_root_dir(
    workspace_root: &Path,
    layer: ArtifactLayer,
    artifact_id: Uuid,
) -> PathBuf {
    artifact_store_root(workspace_root)
        .join(layer.as_str())
        .join(artifact_id.to_string())
}

pub fn artifact_root_rel(layer: ArtifactLayer, artifact_id: Uuid) -> String {
    format!(
        "{}/{}/{}/{}",
        HANDSHAKE_DIR,
        ARTIFACTS_DIR,
        layer.as_str(),
        artifact_id
    )
}

/// Canonical sha256 -> bare lowercase hex. This is THE crate-level helper; the ~40 private
/// copies across the crate are being folded onto it (see `normalize_sha256_hex_ref` for the
/// three ref spellings in use).
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

/// The three content-hash spellings the tree has accumulated. `Bare` is canonical for storage
/// columns and manifests; the two prefixed forms are accepted on input and emitted only where a
/// consumer contract demands them (`artifact://sha256/<hex>` is the Flight Recorder / memory
/// artifact-ref contract; `sha256-<hex>` appears in ETags and legacy aggregate ids;
/// `sha256:<hex>` is the Atelier row spelling).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sha256RefFormat {
    Bare,
    ColonPrefixed,
    DashPrefixed,
    ArtifactUrl,
}

/// Accept any of the known spellings and return the bare lowercase 64-hex digest plus the
/// format it arrived in; `None` when the digest is not 64 hex characters.
pub fn normalize_sha256_hex_ref(value: &str) -> Option<(String, Sha256RefFormat)> {
    let trimmed = value.trim();
    let (hex_part, format) = if let Some(rest) = trimmed.strip_prefix("artifact://sha256/") {
        (rest, Sha256RefFormat::ArtifactUrl)
    } else if let Some(rest) = trimmed.strip_prefix("sha256:") {
        (rest, Sha256RefFormat::ColonPrefixed)
    } else if let Some(rest) = trimmed.strip_prefix("sha256-") {
        (rest, Sha256RefFormat::DashPrefixed)
    } else {
        (trimmed, Sha256RefFormat::Bare)
    };
    if hex_part.len() != 64 || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((hex_part.to_ascii_lowercase(), format))
}

/// Render a bare digest in one of the known spellings.
pub fn format_sha256_ref(bare_hex: &str, format: Sha256RefFormat) -> String {
    match format {
        Sha256RefFormat::Bare => bare_hex.to_ascii_lowercase(),
        Sha256RefFormat::ColonPrefixed => format!("sha256:{}", bare_hex.to_ascii_lowercase()),
        Sha256RefFormat::DashPrefixed => format!("sha256-{}", bare_hex.to_ascii_lowercase()),
        Sha256RefFormat::ArtifactUrl => {
            format!("artifact://sha256/{}", bare_hex.to_ascii_lowercase())
        }
    }
}

/// True when two content hashes in any known spelling name the same digest.
pub fn sha256_refs_match(left: &str, right: &str) -> bool {
    match (normalize_sha256_hex_ref(left), normalize_sha256_hex_ref(right)) {
        (Some((l, _)), Some((r, _))) => l == r,
        _ => false,
    }
}

fn normalize_rel_path(input: &str) -> String {
    input
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_string()
}

fn ensure_safe_rel_path(rel_path: &str) -> Result<(), ArtifactError> {
    let path = Path::new(rel_path);
    if path.is_absolute() {
        return Err(ArtifactError::PathTraversalBlocked {
            path: rel_path.to_string(),
        });
    }
    for component in path.components() {
        match component {
            Component::ParentDir | Component::Prefix(_) | Component::RootDir => {
                return Err(ArtifactError::PathTraversalBlocked {
                    path: rel_path.to_string(),
                });
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn ensure_root_escape_blocked(root: &Path, target_path: &Path) -> Result<(), ArtifactError> {
    let root = fs::canonicalize(root)?;
    let parent = target_path
        .parent()
        .ok_or_else(|| ArtifactError::InvalidRelPath {
            path: target_path.to_string_lossy().to_string(),
        })?;
    fs::create_dir_all(parent)?;
    let parent_canon = fs::canonicalize(parent)?;
    if !parent_canon.starts_with(&root) {
        return Err(ArtifactError::RootEscape {
            path: target_path.to_string_lossy().to_string(),
        });
    }
    Ok(())
}

/// Atomic file write (temp + fsync + publication) with best-effort parent dir fsync.
/// Write-once publication uses a hard link so a concurrent winner is never replaced. With
/// `overwrite` the rename replaces the old file in one step. Windows writes through
/// `native_artifact_custody` instead.
#[cfg(not(windows))]
fn write_file_atomic_inner(
    root: &Path,
    target_path: &Path,
    bytes: &[u8],
    overwrite: bool,
) -> Result<(), ArtifactError> {
    ensure_root_escape_blocked(root, target_path)?;

    let parent = target_path
        .parent()
        .ok_or_else(|| ArtifactError::InvalidRelPath {
            path: target_path.to_string_lossy().to_string(),
        })?;
    let parent_canon = fs::canonicalize(parent)?;

    let tmp_name = format!(".hsk_tmp_{}", Uuid::now_v7());
    let tmp_path = parent_canon.join(tmp_name);
    let mut tmp_file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)?;
    tmp_file.write_all(bytes)?;
    tmp_file.sync_all()?;
    drop(tmp_file);

    if overwrite && target_path.is_dir() {
        let _ = fs::remove_file(&tmp_path);
        return Err(ArtifactError::Io(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "target path exists and is a directory",
        )));
    }

    let publication = if overwrite {
        fs::rename(&tmp_path, target_path)
    } else {
        fs::hard_link(&tmp_path, target_path)
    };
    if let Err(err) = publication {
        let _ = fs::remove_file(&tmp_path);
        return Err(ArtifactError::Io(err));
    }
    if !overwrite {
        let _ = fs::remove_file(&tmp_path);
    }

    if let Ok(dir_handle) = fs::File::open(&parent_canon) {
        let _ = dir_handle.sync_all();
    }
    Ok(())
}

/// Deterministic, canonical BundleIndex (sorted paths + per-item content_hash + size_bytes).
pub fn canonical_bundle_index(mut entries: Vec<BundleIndexEntry>) -> Vec<BundleIndexEntry> {
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    entries
}

pub fn bundle_index_json(entries: &[BundleIndexEntry]) -> Result<Vec<u8>, ArtifactError> {
    let mut normalized: Vec<BundleIndexEntry> = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry.path.trim().is_empty() {
            return Err(ArtifactError::InvalidRelPath {
                path: entry.path.clone(),
            });
        }
        let rel = normalize_rel_path(&entry.path);
        ensure_safe_rel_path(&rel)?;
        if rel.contains(':') {
            return Err(ArtifactError::PathTraversalBlocked { path: rel });
        }
        normalized.push(BundleIndexEntry {
            path: rel,
            content_hash: entry.content_hash.clone(),
            size_bytes: entry.size_bytes,
        });
    }
    let normalized = canonical_bundle_index(normalized);
    Ok(serde_json::to_vec(&normalized)?)
}

pub fn bundle_index_content_hash(bundle_index_json: &[u8]) -> String {
    sha256_hex(bundle_index_json)
}

pub fn compute_entries_index(
    entries: &[ArtifactWriteEntry],
    exclude_paths: &[String],
) -> Result<(Vec<BundleIndexEntry>, u64), ArtifactError> {
    let mut index: Vec<BundleIndexEntry> = Vec::new();
    let mut total_size: u64 = 0;

    for entry in entries {
        let rel = normalize_rel_path(&entry.rel_path);
        if rel.trim().is_empty() {
            return Err(ArtifactError::InvalidRelPath { path: rel });
        }
        ensure_safe_rel_path(&rel)?;
        if rel.contains(':') {
            return Err(ArtifactError::PathTraversalBlocked { path: rel });
        }

        total_size = total_size.saturating_add(entry.bytes.len() as u64);
        if exclude_paths.iter().any(|p| normalize_rel_path(p) == rel) {
            continue;
        }
        let content_hash = sha256_hex(&entry.bytes);
        index.push(BundleIndexEntry {
            path: rel,
            content_hash,
            size_bytes: entry.bytes.len() as u64,
        });
    }

    Ok((canonical_bundle_index(index), total_size))
}

/// The files of a folder export or a folder artifact: safe relative paths in their given order.
fn folder_files(entries: &[ArtifactWriteEntry]) -> Result<Vec<(PathBuf, &[u8])>, ArtifactError> {
    let mut files = Vec::with_capacity(entries.len());
    for entry in entries {
        let rel = normalize_rel_path(&entry.rel_path);
        ensure_safe_rel_path(&rel)?;
        if rel.contains(':') {
            return Err(ArtifactError::PathTraversalBlocked { path: rel });
        }
        let path: PathBuf = Path::new(&rel)
            .components()
            .filter(|part| matches!(part, Component::Normal(_)))
            .collect();
        if path.as_os_str().is_empty() {
            return Err(ArtifactError::InvalidRelPath { path: rel });
        }
        files.push((path, entry.bytes.as_slice()));
    }
    Ok(files)
}

fn check_retention(manifest: &ArtifactManifest) -> Result<(), ArtifactError> {
    if (matches!(manifest.kind, ArtifactPayloadKind::PromptPayload)
        || matches!(manifest.classification, ArtifactClassification::High))
        && manifest.retention_ttl_days.is_none()
    {
        return Err(ArtifactError::MissingRetentionTtlDays {
            artifact_id: manifest.artifact_id,
            kind: manifest.kind,
        });
    }
    Ok(())
}

fn check_payload_hash(manifest: &ArtifactManifest, payload: &[u8]) -> Result<(), ArtifactError> {
    if manifest.content_hash != sha256_hex(payload) || manifest.size_bytes != payload.len() as u64 {
        return Err(ArtifactError::ContentHashMismatch);
    }
    Ok(())
}

#[cfg(not(windows))]
fn write_artifact_manifest_atomic_inner(
    artifact_root: &Path,
    manifest: &ArtifactManifest,
) -> Result<(), ArtifactError> {
    let manifest_path = artifact_root.join(ARTIFACT_MANIFEST_FILENAME);
    let bytes = serde_json::to_vec_pretty(manifest)?;
    write_file_atomic_inner(artifact_root, &manifest_path, &bytes, false)
}

/// Inputs for a streaming single-file artifact write whose content hash and size are NOT known
/// up front (an HTTP upload, a video file, a render being produced). Everything the manifest
/// needs except `content_hash` / `size_bytes` / `created_at`, plus the ingest ceiling.
#[derive(Debug, Clone)]
pub struct StreamingFileArtifactSpec {
    pub artifact_id: Uuid,
    pub layer: ArtifactLayer,
    pub mime: String,
    pub filename_hint: Option<String>,
    pub created_by_job_id: Option<Uuid>,
    pub source_entity_refs: Vec<EntityRef>,
    pub source_artifact_refs: Vec<ArtifactHandle>,
    pub classification: ArtifactClassification,
    pub exportable: bool,
    pub retention_ttl_days: Option<u32>,
    pub pinned: Option<bool>,
    /// Hard ceiling in bytes. The write aborts and attempts temporary-file cleanup when the
    /// stream would exceed it; there is no unbounded-ingest path on this store.
    pub max_bytes: u64,
}

/// Streaming, size-capped counterpart of [`write_file_artifact`]: bytes are hashed and counted
/// as they arrive and written to a temp file inside the artifact root, so peak memory is one
/// chunk, not the payload. The manifest is written only after the payload is fsynced and
/// published. Cancellation or a crash can leave temporary files or a payload without a
/// manifest; cleanup is best effort and L1 has no automatic reclamation. The same
/// write-once, hash-addressed contract as the buffered writer holds: an existing `payload` is
/// never overwritten, and the returned manifest's `content_hash` is the sha256 of exactly the
/// bytes on disk. This is the ingest primitive the Studio placed-asset binding needs for video
/// and other bulk binary ([STU-ASSET-008]).
///
/// On [`ArtifactError::SizeLimitExceeded`] this stops reading at the ceiling. An HTTP caller
/// should pass `&mut stream` (a `&mut S` is itself a `Stream` when `S: Stream + Unpin`) so it
/// keeps the body and can drain a bounded remainder before answering 413 — a server that stops
/// reading and responds immediately makes the peer observe a connection reset instead of the
/// status.
#[cfg(not(windows))]
async fn write_file_artifact_streaming_inner<S, B, E>(
    workspace_root: &Path,
    spec: StreamingFileArtifactSpec,
    mut stream: S,
) -> Result<ArtifactManifest, ArtifactError>
where
    S: futures_util::Stream<Item = Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
    E: std::fmt::Display,
{
    use tokio::io::AsyncWriteExt;

    if matches!(spec.classification, ArtifactClassification::High)
        && spec.retention_ttl_days.is_none()
    {
        return Err(ArtifactError::MissingRetentionTtlDays {
            artifact_id: spec.artifact_id,
            kind: ArtifactPayloadKind::File,
        });
    }
    if spec.max_bytes == 0 {
        return Err(ArtifactError::SizeLimitExceeded {
            limit_bytes: 0,
            observed_bytes: 0,
        });
    }

    let artifact_root = artifact_root_dir(workspace_root, spec.layer, spec.artifact_id);
    fs::create_dir_all(&artifact_root)?;
    let artifact_root_canon = fs::canonicalize(&artifact_root)?;
    let payload_path = artifact_root_canon.join("payload");
    if payload_path.exists() {
        return Err(ArtifactError::Io(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "artifact payload already exists (write-once store)",
        )));
    }
    ensure_root_escape_blocked(&artifact_root_canon, &payload_path)?;

    let tmp_path = artifact_root_canon.join(format!(".hsk_tmp_{}", Uuid::now_v7()));
    let mut tmp_file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .await?;

    let mut hasher = Sha256::new();
    let mut observed: u64 = 0;
    let outcome: Result<(), ArtifactError> = async {
        while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
            let chunk = chunk.map_err(|err| ArtifactError::Stream(err.to_string()))?;
            let bytes = chunk.as_ref();
            let next = observed.saturating_add(bytes.len() as u64);
            if next > spec.max_bytes {
                return Err(ArtifactError::SizeLimitExceeded {
                    limit_bytes: spec.max_bytes,
                    observed_bytes: next,
                });
            }
            hasher.update(bytes);
            tmp_file.write_all(bytes).await?;
            observed = next;
        }
        if observed == 0 {
            return Err(ArtifactError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "empty payload stream",
            )));
        }
        tmp_file.sync_all().await?;
        Ok(())
    }
    .await;
    drop(tmp_file);
    if let Err(err) = outcome {
        let _ = fs::remove_file(&tmp_path);
        let _ = fs::remove_dir(&artifact_root_canon);
        return Err(err);
    }

    // The preflight exists check can become stale while reading the stream.
    // Linking publishes only if the destination is still absent.
    if let Err(err) = fs::hard_link(&tmp_path, &payload_path) {
        let _ = fs::remove_file(&tmp_path);
        let _ = fs::remove_dir(&artifact_root_canon);
        return Err(ArtifactError::Io(err));
    }
    let _ = fs::remove_file(&tmp_path);
    if let Ok(dir_handle) = fs::File::open(&artifact_root_canon) {
        let _ = dir_handle.sync_all();
    }

    let manifest = ArtifactManifest {
        artifact_id: spec.artifact_id,
        layer: spec.layer,
        kind: ArtifactPayloadKind::File,
        mime: spec.mime,
        filename_hint: spec.filename_hint,
        created_at: Utc::now(),
        created_by_job_id: spec.created_by_job_id,
        source_entity_refs: spec.source_entity_refs,
        source_artifact_refs: spec.source_artifact_refs,
        content_hash: hex::encode(hasher.finalize()),
        size_bytes: observed,
        classification: spec.classification,
        exportable: spec.exportable,
        retention_ttl_days: spec.retention_ttl_days,
        pinned: spec.pinned,
        hash_basis: None,
        hash_exclude_paths: Vec::new(),
    };
    if let Err(err) = write_artifact_manifest_atomic_inner(&artifact_root_canon, &manifest) {
        // Publication succeeded for this writer; a losing writer returns above
        // and must never remove another writer's published payload.
        let _ = fs::remove_file(&payload_path);
        let _ = fs::remove_dir(&artifact_root_canon);
        return Err(err);
    }
    Ok(manifest)
}

/// `target_path` below `root`, with links in both resolved as far as they exist.
#[cfg(windows)]
fn target_below_root(root: &Path, target_path: &Path) -> Result<PathBuf, ArtifactError> {
    let escape = || ArtifactError::RootEscape { path: target_path.to_string_lossy().into_owned() };
    let root = fs::canonicalize(root)?;
    let mut missing = vec![target_path.file_name().ok_or_else(escape)?];
    let mut existing = target_path.parent().ok_or_else(escape)?;
    while !existing.exists() {
        missing.push(existing.file_name().ok_or_else(escape)?);
        existing = existing.parent().ok_or_else(escape)?;
    }
    let mut below = fs::canonicalize(existing)?.strip_prefix(&root).map_err(|_| escape())?.to_path_buf();
    below.extend(missing.into_iter().rev());
    Ok(below)
}

/// The existing folder that a write holds as its root, and the path of `root` below it. Inside an
/// artifact store the root is the workspace, so every folder from there on is checked and held.
/// The path below is not resolved: a link in it is refused.
#[cfg(windows)]
fn custody_root(root: &Path) -> Result<(PathBuf, PathBuf), ArtifactError> {
    let invalid = || ArtifactError::InvalidRelPath { path: root.to_string_lossy().into_owned() };
    let absolute = if root.is_absolute() { root.to_path_buf() } else { std::env::current_dir()?.join(root) };
    let mut selected = absolute.as_path();
    for ancestor in absolute.ancestors() {
        if ancestor.file_name().is_some_and(|name| name == ARTIFACTS_DIR) {
            if let Some(handshake) = ancestor.parent() {
                if handshake.file_name().is_some_and(|name| name == HANDSHAKE_DIR) {
                    selected = handshake.parent().ok_or_else(invalid)?;
                    break;
                }
            }
        }
    }
    while !selected.exists() {
        selected = selected.parent().ok_or_else(invalid)?;
    }
    let below = absolute.strip_prefix(selected).map_err(|_| invalid())?.to_path_buf();
    Ok((fs::canonicalize(selected)?, below))
}

#[cfg(windows)]
type LegacyPhysicalInventory = Arc<LegacyPhysicalResources>;

#[cfg(windows)]
struct LegacyPhysicalResources {
    native: Mutex<native_artifact_custody::Custody>,
    frames: Arc<tokio::sync::Semaphore>,
    workers: Mutex<Vec<tokio::task::JoinHandle<Result<(), ArtifactError>>>>,
    settled: Mutex<Vec<Result<Result<(), ArtifactError>, tokio::task::JoinError>>>,
    admission_frozen: std::sync::atomic::AtomicBool,
}

#[cfg(windows)]
fn retained_legacy_physical_inventories() -> &'static Mutex<Vec<LegacyPhysicalInventory>> {
    static INVENTORIES: std::sync::OnceLock<Mutex<Vec<LegacyPhysicalInventory>>> =
        std::sync::OnceLock::new();
    INVENTORIES.get_or_init(|| Mutex::new(Vec::new()))
}

#[cfg(windows)]
struct LegacyArtifactPhysicalFlight {
    inventory: LegacyPhysicalInventory,
    _frame: tokio::sync::OwnedSemaphorePermit,
    physically_closed: bool,
    target_relative: PathBuf,
}

#[cfg(windows)]
impl LegacyArtifactPhysicalFlight {
    /// Resolves the root of the write. No handle is open yet; [`Self::acquire`] or the first
    /// worker of an upload takes them.
    fn prepare(root: &Path) -> Result<(Self, PathBuf), ArtifactError> {
        // Recovery is a physical release, never a Parent terminal.
        let _ = recover_retained_legacy_physical_inventories();
        let (root, target_relative) = custody_root(root)?;
        let inventory = Arc::new(LegacyPhysicalResources {
            native: Mutex::new(native_artifact_custody::Custody::new_legacy()),
            frames: Arc::new(tokio::sync::Semaphore::new(1)),
            workers: Mutex::new(Vec::new()),
            settled: Mutex::new(Vec::new()),
            admission_frozen: std::sync::atomic::AtomicBool::new(false),
        });
        let frame = Arc::clone(&inventory.frames).try_acquire_owned().map_err(|_| {
            ArtifactError::PublicationCustody("legacy frame lease unavailable".into())
        })?;
        // Strong retention precedes the first native acquisition.
        retained_legacy_physical_inventories().lock().map_err(|_| {
            ArtifactError::PublicationCustody("legacy physical inventory retention poisoned".into())
        })?.push(Arc::clone(&inventory));
        Ok((Self { inventory, _frame: frame, physically_closed: false, target_relative }, root))
    }

    fn acquire(root: &Path) -> Result<Self, ArtifactError> {
        let (mut flight, root) = Self::prepare(root)?;
        let acquired = match flight.inventory.native.lock() {
            Ok(mut native) => native.acquire(&root),
            Err(_) => Err(ArtifactError::PublicationCustody("legacy physical inventory poisoned".into())),
        };
        flight.settle(acquired)?;
        Ok(flight)
    }

    /// After a failure: releases everything and reports that failure.
    fn settle(&mut self, outcome: Result<(), ArtifactError>) -> Result<(), ArtifactError> {
        if outcome.is_err() { return self.finish(outcome); }
        outcome
    }

    /// Ends the write: a failed one removes its own files, and every handle is closed. The first
    /// error is the one that is reported.
    fn finish<T>(&mut self, outcome: Result<T, ArtifactError>) -> Result<T, ArtifactError> {
        match (self.close(outcome.is_ok()), outcome) {
            (Ok(()), outcome) => outcome,
            (Err(close), Ok(_)) => Err(close),
            (Err(close), Err(error)) => {
                tracing::warn!(target: "handshake_core::artifacts", error = %close,
                    "the handles of a failed artifact write are not released yet");
                Err(error)
            }
        }
    }

    fn close(&mut self, keep: bool) -> Result<(), ArtifactError> {
        self.inventory.admission_frozen.store(true, std::sync::atomic::Ordering::SeqCst);
        if !observe_legacy_workers(&self.inventory)? {
            return Err(ArtifactError::PublicationCustody("legacy I/O has not settled".into()));
        }
        self.inventory.native.lock().map_err(|_| {
            ArtifactError::PublicationCustody("legacy physical inventory poisoned".into())
        })?.close_legacy(keep)?;
        self.physically_closed = true;
        retained_legacy_physical_inventories().lock().map_err(|_| {
            ArtifactError::PublicationCustody("legacy physical inventory retention poisoned".into())
        })?.retain(|entry| !Arc::ptr_eq(entry, &self.inventory));
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for LegacyArtifactPhysicalFlight {
    fn drop(&mut self) {
        // A cancelled upload. While one of its workers still runs, the inventory stays and the next
        // artifact operation releases it.
        if !self.physically_closed && self.close(false).is_err() {
            if let Ok(mut inventory) = self.inventory.native.try_lock() {
                inventory.freeze_uncertainty();
            }
        }
    }
}

#[cfg(windows)]
fn observe_legacy_workers(inventory: &LegacyPhysicalInventory) -> Result<bool, ArtifactError> {
    use futures_util::FutureExt;
    let mut workers = inventory.workers.lock().map_err(|_| {
        ArtifactError::PublicationCustody("legacy worker inventory poisoned".into())
    })?;
    let mut settled = inventory.settled.lock().map_err(|_| {
        ArtifactError::PublicationCustody("legacy settled inventory poisoned".into())
    })?;
    while let Some(worker) = workers.last_mut() {
        // Poll a borrowed retained handle. Pending never consumes/detaches the owner.
        let Some(outcome) = (&mut *worker).now_or_never() else { return Ok(false); };
        settled.push(outcome);
        workers.pop();
    }
    Ok(true)
}

#[cfg(windows)]
fn recover_retained_legacy_physical_inventories() -> Result<usize, ArtifactError> {
    let inventories = retained_legacy_physical_inventories().lock().map_err(|_| {
        ArtifactError::PublicationCustody("legacy physical inventory retention poisoned".into())
    })?.clone();
    let mut released = 0;
    let mut first_error = None;
    for inventory in inventories {
        // A free owned frame lease establishes frame exclusion, not I/O settlement.
        let Ok(_frame) = Arc::clone(&inventory.frames).try_acquire_owned() else { continue; };
        inventory.admission_frozen.store(true, std::sync::atomic::Ordering::SeqCst);
        match observe_legacy_workers(&inventory) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => { first_error.get_or_insert(error); continue; }
        }
        let Ok(mut native) = inventory.native.try_lock() else { continue; };
        native.freeze_uncertainty();
        // Nobody received the result of this write, so its files go.
        if let Err(error) = native.close_legacy(false) {
            first_error.get_or_insert(error);
            continue;
        }
        drop(native);
        retained_legacy_physical_inventories().lock().map_err(|_| {
            ArtifactError::PublicationCustody("legacy physical inventory retention poisoned".into())
        })?.retain(|entry| !Arc::ptr_eq(entry, &inventory));
        released += 1;
    }
    match first_error { Some(error) => Err(error), None => Ok(released) }
}

#[cfg(windows)]
async fn run_legacy_blocking_io(
    flight: &LegacyArtifactPhysicalFlight,
    operation: impl FnOnce(&mut native_artifact_custody::Custody) -> Result<(), ArtifactError> + Send + 'static,
) -> Result<(), ArtifactError> {
    use std::future::Future;
    let inventory = Arc::clone(&flight.inventory);
    {
        let mut workers = inventory.workers.lock().map_err(|_| {
            ArtifactError::PublicationCustody("legacy worker inventory poisoned".into())
        })?;
        if inventory.admission_frozen.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(ArtifactError::PublicationCustody("legacy worker admission frozen".into()));
        }
        let (start, ready) = std::sync::mpsc::channel::<()>();
        let worker_inventory = Arc::clone(&inventory);
        let worker = tokio::task::spawn_blocking(move || {
            ready.recv().map_err(|_| ArtifactError::PublicationCustody("legacy worker was not admitted".into()))?;
            let mut native = worker_inventory.native.lock().map_err(|_| {
                ArtifactError::PublicationCustody("legacy physical inventory poisoned".into())
            })?;
            operation(&mut native)
        });
        workers.push(worker);
        // The worker cannot touch the filesystem before its actual join handle is retained.
        start.send(()).map_err(|_| ArtifactError::PublicationCustody("legacy worker start failed".into()))?;
    }
    std::future::poll_fn(|context| {
        let mut workers = match inventory.workers.lock() {
            Ok(workers) => workers,
            Err(_) => return std::task::Poll::Ready(Err(ArtifactError::PublicationCustody("legacy worker inventory poisoned".into()))),
        };
        let Some(worker) = workers.last_mut() else {
            return std::task::Poll::Ready(Err(ArtifactError::PublicationCustody("legacy worker join owner missing".into())));
        };
        let mut settled = match inventory.settled.lock() {
            Ok(settled) => settled,
            Err(_) => return std::task::Poll::Ready(Err(ArtifactError::PublicationCustody("legacy settled inventory poisoned".into()))),
        };
        let outcome = match std::pin::Pin::new(worker).poll(context) {
            std::task::Poll::Pending => return std::task::Poll::Pending,
            std::task::Poll::Ready(outcome) => outcome,
        };
        let error = match &outcome {
            Ok(Ok(())) => None,
            Ok(Err(ArtifactError::Io(error))) => Some(ArtifactError::Io(
                error.raw_os_error().map(io::Error::from_raw_os_error)
                    .unwrap_or_else(|| io::Error::new(error.kind(), error.to_string())))),
            Ok(Err(ArtifactError::PublicationCustody(message))) => Some(ArtifactError::PublicationCustody(message.clone())),
            Ok(Err(error)) => Some(ArtifactError::PublicationCustody(error.to_string())),
            Err(error) => Some(ArtifactError::PublicationCustody(format!("legacy I/O worker terminated: {error}"))),
        };
        settled.push(outcome);
        workers.pop();
        std::task::Poll::Ready(error.map_or(Ok(()), Err))
    }).await
}

/// Runs one write with its root held. `operation` gets the path of `root` below the held root.
#[cfg(windows)]
fn with_artifact_custody<T>(
    root: &Path,
    operation: impl FnOnce(&mut native_artifact_custody::Custody, &Path) -> Result<T, ArtifactError>,
) -> Result<T, ArtifactError> {
    let mut flight = LegacyArtifactPhysicalFlight::acquire(root)?;
    let outcome = match flight.inventory.native.lock() {
        Ok(mut native) => operation(&mut native, &flight.target_relative),
        Err(_) => Err(ArtifactError::PublicationCustody("legacy physical inventory poisoned".into())),
    };
    flight.finish(outcome)
}

/// Writes one file below `root`: temporary file, sync, rename. With `overwrite` the old file stays
/// until the new one takes its name.
pub fn write_file_atomic(root: &Path, target_path: &Path, bytes: &[u8], overwrite: bool)
    -> Result<(), ArtifactError> {
    #[cfg(windows)]
    {
        with_artifact_custody(root, |native, folder|
            native.write_file(&folder.join(target_below_root(root, target_path)?), bytes, overwrite))
    }
    #[cfg(not(windows))]
    {
        write_file_atomic_inner(root, target_path, bytes, overwrite)
    }
}

/// LocalFile materialize: writes a set of files into `export_root`, which may already hold other
/// files. Paths are traversal-safe and each file is published atomically. On Windows every folder
/// on the way to a file is opened relative to its parent, refused if it is a link, and held.
pub fn materialize_local_dir(export_root: &Path, entries: &[ArtifactWriteEntry], overwrite: bool)
    -> Result<Vec<String>, ArtifactError> {
    if !export_root.is_absolute() {
        return Err(ArtifactError::InvalidRelPath {
            path: export_root.to_string_lossy().to_string(),
        });
    }
    if export_root.exists() && !export_root.is_dir() {
        return Err(ArtifactError::Io(io::Error::new(
            io::ErrorKind::NotADirectory,
            "export_root is not a directory",
        )));
    }
    let files = folder_files(entries)?;
    #[cfg(windows)]
    with_artifact_custody(export_root, |native, folder| {
        native.create_folder(folder)?;
        for (relative, bytes) in &files {
            native.write_file(&folder.join(relative), bytes, overwrite)?;
        }
        Ok(())
    })?;
    #[cfg(not(windows))]
    {
        fs::create_dir_all(export_root)?;
        let export_root = fs::canonicalize(export_root)?;
        for (relative, bytes) in &files {
            write_file_atomic_inner(&export_root, &export_root.join(relative), bytes, overwrite)?;
        }
    }
    let mut materialized_paths: Vec<String> =
        entries.iter().map(|entry| normalize_rel_path(&entry.rel_path)).collect();
    materialized_paths.sort();
    Ok(materialized_paths)
}

/// LocalFile materialize of a whole export directory as ONE publication (Master Spec
/// 2.3.10.10: atomic write temp + fsync + rename; traversal-safe). All entries are written
/// into a sibling temp directory of `export_root` and appear only through one directory
/// rename. On Windows the parent of `export_root` is held for the whole operation, but shared:
/// others can still write in it, also another export. Only the temp directory is closed to them.
/// `export_root` must be absent or an empty directory (replaced); anything else fails closed
/// with `AlreadyExists`.
pub fn materialize_local_dir_published(export_root: &Path, entries: &[ArtifactWriteEntry])
    -> Result<Vec<String>, ArtifactError> {
    let invalid = || ArtifactError::InvalidRelPath { path: export_root.to_string_lossy().into_owned() };
    if !export_root.is_absolute() {
        return Err(invalid());
    }
    let final_name = match export_root.components().next_back() {
        Some(Component::Normal(name)) => name.to_os_string(),
        _ => return Err(invalid()),
    };
    let parent = export_root.parent().ok_or_else(invalid)?;
    let mut prepared: Vec<(PathBuf, &[u8])> = Vec::with_capacity(entries.len());
    let mut materialized_paths: Vec<String> = Vec::with_capacity(entries.len());
    for entry in entries {
        let rel = normalize_rel_path(&entry.rel_path);
        if rel.trim().is_empty() || materialized_paths.contains(&rel) {
            return Err(ArtifactError::InvalidRelPath { path: rel });
        }
        ensure_safe_rel_path(&rel)?;
        if rel.contains(':') {
            return Err(ArtifactError::PathTraversalBlocked { path: rel });
        }
        prepared.push((PathBuf::from(&rel), entry.bytes.as_slice()));
        materialized_paths.push(rel);
    }
    fs::create_dir_all(parent)?;
    publish_dir(parent, &final_name, &prepared)?;
    materialized_paths.sort();
    Ok(materialized_paths)
}

#[cfg(windows)]
fn publish_dir(parent: &Path, final_name: &std::ffi::OsStr, entries: &[(PathBuf, &[u8])])
    -> Result<(), ArtifactError> {
    with_artifact_custody(parent, |native, folder| native.legacy_publish_dir(folder, final_name, entries))
}

#[cfg(not(windows))]
fn publish_dir(parent: &Path, final_name: &std::ffi::OsStr, entries: &[(PathBuf, &[u8])])
    -> Result<(), ArtifactError> {
    let temp = parent.join(format!(".hsk_export_tmp_{}", Uuid::now_v7()));
    fs::create_dir(&temp)?;
    let outcome = (|| -> Result<(), ArtifactError> {
        for (relative, bytes) in entries {
            let path = temp.join(relative);
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
            file.write_all(bytes)?;
            file.sync_all()?;
        }
        fs::File::open(&temp)?.sync_all()?;
        // rename(2) replaces only an empty target directory; content fails closed.
        fs::rename(&temp, parent.join(final_name))?;
        Ok(())
    })();
    if outcome.is_err() {
        let _ = fs::remove_dir_all(&temp);
    }
    outcome?;
    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Test seam: observe the phases of a publication while its handles are held.
#[cfg(all(test, windows))]
pub(crate) mod publication_test_hook {
    use std::cell::RefCell;
    use std::path::PathBuf;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Phase {
        /// An artifact has its payload and not yet its manifest.
        PayloadPublished,
        EntriesWritten,
        BeforePublish,
        AfterPublish,
    }

    #[derive(Debug, Clone)]
    pub(crate) struct Paths {
        pub(crate) parent: PathBuf,
        pub(crate) temp: PathBuf,
        pub(crate) final_dir: PathBuf,
    }

    type Hook = Box<dyn FnMut(Phase, &Paths)>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(crate) struct Installed;

    impl Drop for Installed {
        fn drop(&mut self) {
            let _ = HOOK.try_with(|slot| slot.borrow_mut().take());
        }
    }

    pub(crate) fn install(hook: impl FnMut(Phase, &Paths) + 'static) -> Installed {
        HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        Installed
    }

    pub(super) fn fire(phase: Phase, paths: &Paths) {
        HOOK.with(|slot| {
            if let Some(hook) = slot.borrow_mut().as_mut() {
                hook(phase, paths);
            }
        });
    }
}

#[cfg(all(test, windows))]
pub(crate) mod whole_directory_publication_tests {
    use super::publication_test_hook::{self, Phase};
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    pub(crate) type Observed = Rc<RefCell<Vec<(Phase, &'static str, Option<i32>)>>>;

    fn os_code<T>(result: io::Result<T>) -> Option<i32> {
        result.err().and_then(|error| error.raw_os_error())
    }

    fn outside_source(dir: &Path) -> PathBuf {
        let path = dir.join(format!("outside-{}", Uuid::now_v7()));
        fs::write(&path, b"outside").expect("outside source");
        path
    }

    /// Writer without custody (new handles) acting at every phase of a folder publication. It may
    /// write into the parent, which is only shared, and removes that file again.
    pub(crate) fn outside_writer(observed: &Observed, outside_dir: PathBuf) -> publication_test_hook::Installed {
        let sink = Rc::clone(observed);
        publication_test_hook::install(move |phase, paths| {
            if phase == Phase::PayloadPublished { return; }
            let record = |row: &'static str, code: Option<i32>| sink.borrow_mut().push((phase, row, code));
            let dir = if phase == Phase::AfterPublish { &paths.final_dir } else { &paths.temp };
            record("rename_file_into_export_dir",
                os_code(fs::rename(outside_source(&outside_dir), dir.join("outside.json"))));
            record("replace_existing_export_file",
                os_code(fs::rename(outside_source(&outside_dir), dir.join("jobs.json"))));
            record("rename_export_dir",
                os_code(fs::rename(dir, outside_dir.join(format!("stolen-{}", Uuid::now_v7())))));
            let in_parent = paths.parent.join("outside.json");
            record("rename_file_into_parent",
                os_code(fs::rename(outside_source(&outside_dir), &in_parent)));
            let _ = fs::remove_file(&in_parent);
            if phase == Phase::EntriesWritten {
                record("open_held_entry_for_write",
                    os_code(fs::OpenOptions::new().write(true).open(dir.join("jobs.json"))));
            }
        })
    }

    pub(crate) fn assert_outside_writer_refused(observed: &Observed) {
        let observed = observed.borrow();
        for phase in [Phase::EntriesWritten, Phase::BeforePublish, Phase::AfterPublish] {
            assert!(observed.iter().any(|(seen, _, _)| *seen == phase), "publication phase {phase:?} not reached");
        }
        for (phase, row, code) in observed.iter() {
            if *row == "rename_file_into_parent" {
                assert_eq!(*code, None, "the parent stays usable for others during {phase:?}");
                continue;
            }
            assert_eq!(*code, Some(32), "outside {row} during {phase:?} must be refused with ERROR_SHARING_VIOLATION");
        }
    }

    #[test]
    fn whole_directory_materialize_refuses_outside_writers_while_gated() {
        let base = tempfile::tempdir().expect("tempdir");
        let outside_dir = base.path().join("outside");
        fs::create_dir_all(&outside_dir).expect("outside dir");
        let exports = base.path().join("exports");
        let export_root = exports.join("bundle");
        let observed: Observed = Rc::default();
        let hook = outside_writer(&observed, outside_dir);
        let entries = vec![
            ArtifactWriteEntry { rel_path: "jobs.json".into(), bytes: b"[]".to_vec() },
            ArtifactWriteEntry { rel_path: "trace.jsonl".into(), bytes: b"{}\n".to_vec() },
        ];
        let paths = materialize_local_dir_published(&export_root, &entries).expect("whole-directory publication");
        drop(hook);
        assert_eq!(paths, vec!["jobs.json".to_string(), "trace.jsonl".to_string()]);
        assert_eq!(fs::read(export_root.join("jobs.json")).expect("published entry"), b"[]");
        assert!(!export_root.join("outside.json").exists());
        let parent_listing: Vec<_> = fs::read_dir(&exports).expect("exports").map(|entry| entry.expect("entry").file_name()).collect();
        assert_eq!(parent_listing, vec![std::ffi::OsString::from("bundle")], "no temp dir or outside file in the parent");
        assert_outside_writer_refused(&observed);
    }

    #[test]
    fn whole_directory_materialize_refuses_non_empty_export_dir() {
        let base = tempfile::tempdir().expect("tempdir");
        let export_root = base.path().join("bundle");
        fs::create_dir_all(&export_root).expect("export dir");
        fs::write(export_root.join("old.json"), b"old").expect("old content");
        let entries = vec![ArtifactWriteEntry { rel_path: "jobs.json".into(), bytes: b"[]".to_vec() }];
        let error = materialize_local_dir_published(&export_root, &entries).expect_err("non-empty target refused");
        assert!(matches!(&error, ArtifactError::Io(inner) if inner.kind() == io::ErrorKind::AlreadyExists), "{error:?}");
        assert_eq!(fs::read(export_root.join("old.json")).expect("old content intact"), b"old");
        let listing: Vec<_> = fs::read_dir(&export_root).expect("export dir").map(|entry| entry.expect("entry").file_name()).collect();
        assert_eq!(listing, vec![std::ffi::OsString::from("old.json")], "refused export directory untouched");
        let parent_listing: Vec<_> = fs::read_dir(base.path()).expect("parent").map(|entry| entry.expect("entry").file_name()).collect();
        assert_eq!(parent_listing, vec![std::ffi::OsString::from("bundle")], "no temp dir in the parent");
    }
}

#[cfg(all(test, windows))]
mod artifact_store_tests {
    use super::publication_test_hook::{self, Phase};
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::process::CommandExt;
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CHILD_LOCK: &str = "HANDSHAKE_TEST_CHILD_LOCK";
    const CHILD_READY: &str = "child is ready";

    fn workspace(base: &tempfile::TempDir) -> PathBuf {
        let root = fs::canonicalize(base.path()).expect("base").join("workspace");
        fs::create_dir_all(&root).expect("workspace");
        root
    }

    fn manifest(id: Uuid, payload: &[u8]) -> ArtifactManifest {
        ArtifactManifest {
            artifact_id: id,
            layer: ArtifactLayer::L1,
            kind: ArtifactPayloadKind::File,
            mime: "application/octet-stream".into(),
            filename_hint: None,
            created_at: Utc::now(),
            created_by_job_id: None,
            source_entity_refs: Vec::new(),
            source_artifact_refs: Vec::new(),
            content_hash: sha256_hex(payload),
            size_bytes: payload.len() as u64,
            classification: ArtifactClassification::Low,
            exportable: true,
            retention_ttl_days: None,
            pinned: None,
            hash_basis: None,
            hash_exclude_paths: Vec::new(),
        }
    }

    fn spec(id: Uuid) -> StreamingFileArtifactSpec {
        StreamingFileArtifactSpec {
            artifact_id: id,
            layer: ArtifactLayer::L1,
            mime: "application/octet-stream".into(),
            filename_hint: None,
            created_by_job_id: None,
            source_entity_refs: Vec::new(),
            source_artifact_refs: Vec::new(),
            classification: ArtifactClassification::Low,
            exportable: true,
            retention_ttl_days: None,
            pinned: None,
            max_bytes: 64,
        }
    }

    fn folder(root: &Path, id: Uuid) -> PathBuf {
        artifact_root_dir(root, ArtifactLayer::L1, id)
    }

    fn write(root: &Path, payload: &[u8]) -> Result<Uuid, ArtifactError> {
        let id = Uuid::now_v7();
        write_file_artifact(root, &manifest(id, payload), payload).map(|()| id)
    }

    fn names(folder: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(folder)
            .expect("folder")
            .map(|entry| entry.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// A virus scanner can keep a removed file or folder visible for a moment.
    fn assert_gone(path: &Path) {
        let deadline = Instant::now() + ARTIFACT_STORE_WAIT;
        while !matches!(fs::symlink_metadata(path), Err(error) if error.kind() == io::ErrorKind::NotFound) {
            assert!(Instant::now() < deadline, "{} is still there", path.display());
            std::thread::sleep(ARTIFACT_STORE_POLL);
        }
    }

    fn assert_complete(root: &Path, id: Uuid, payload: &[u8]) {
        assert_eq!(read_file_artifact(root, ArtifactLayer::L1, id).expect("artifact"), payload);
        assert_eq!(names(&folder(root, id)), ["artifact.json", "payload"]);
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime")
    }

    /// An upload on its own thread. It is past its first step, so its temporary file is open.
    struct Upload {
        chunks: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
        done: std::thread::JoinHandle<Result<ArtifactManifest, ArtifactError>>,
    }

    impl Upload {
        fn start(root: &Path, id: Uuid) -> Self {
            let (chunks, receiver) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
            let (entered, started) = mpsc::channel();
            let root = root.to_path_buf();
            let done = std::thread::spawn(move || {
                let stream = futures_util::stream::unfold((receiver, Some(entered)), |(mut receiver, entered)| async move {
                    if let Some(entered) = entered { let _ = entered.send(()); }
                    receiver.recv().await.map(|chunk| (Ok::<_, io::Error>(chunk), (receiver, None)))
                });
                runtime().block_on(write_file_artifact_streaming(&root, spec(id), Box::pin(stream)))
            });
            if started.recv_timeout(Duration::from_secs(30)).is_err() {
                panic!("the upload did not start: {:?}", done.join());
            }
            Self { chunks, done }
        }

        fn finish(self, payload: &[u8]) -> Result<ArtifactManifest, ArtifactError> {
            self.chunks.send(payload.to_vec()).expect("chunk");
            self.fail()
        }

        /// Without a chunk the upload ends as an empty one, which is refused.
        fn fail(self) -> Result<ArtifactManifest, ArtifactError> {
            drop(self.chunks);
            self.done.join().expect("upload thread")
        }
    }

    /// Another process, started from this test program. It stands in `folder`, and holds the lock
    /// file if there is one.
    struct OtherProcess(Child);

    impl OtherProcess {
        fn start(folder: &Path, lock: Option<&Path>) -> Self {
            let mut command = Command::new(std::env::current_exe().expect("test program"));
            command
                .args(["storage::artifacts::artifact_store_tests::other_process", "--exact", "--ignored", "--nocapture"])
                .current_dir(plain(folder))
                .env(CHILD_LOCK, lock.map(Path::as_os_str).unwrap_or_default())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW);
            let mut child = Self(command.spawn().expect("other process"));
            let output = child.0.stdout.take().expect("output");
            let ready = BufReader::new(output).lines().map_while(Result::ok).any(|line| line.contains(CHILD_READY));
            assert!(ready, "the other process ended early");
            child
        }
    }

    impl Drop for OtherProcess {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    #[ignore = "the other process of the tests in this module"]
    fn other_process() {
        let Some(lock) = std::env::var_os(CHILD_LOCK) else { return; };
        let _lock = (!lock.is_empty()).then(|| {
            fs::OpenOptions::new().read(true).share_mode(0).open(&lock).expect("lock")
        });
        println!("{CHILD_READY}");
        // Ends with the parent, also when that one is killed.
        let _ = io::stdin().read_line(&mut String::new());
    }

    /// Other programs do not all know the verbatim form of a path.
    fn plain(path: &Path) -> String {
        path.to_string_lossy().trim_start_matches(r"\\?\").replace('/', "\\")
    }

    fn link_folder(link: &Path, target: &Path) {
        let output = Command::new("cmd")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(plain(link))
            .arg(plain(target))
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .expect("mklink");
        assert!(output.status.success(), "{output:?}");
    }

    fn resources(root: &Path) -> ArtifactPublicationResources {
        ArtifactPublicationResources::new(Uuid::now_v7(), root.to_path_buf())
    }

    fn close(resources: &ArtifactPublicationResources, committed: bool) {
        resources.inventory.lock().expect("inventory").native.close(committed).expect("close");
    }

    #[test]
    fn writes_succeed_while_another_process_stands_in_the_workspace() {
        let base = tempfile::tempdir().expect("tempdir");
        let root = workspace(&base);
        write(&root, b"first").expect("creates the store");
        for place in [root.clone(), artifact_store_root(&root)] {
            let _other = OtherProcess::start(&place, None);
            let id = write(&root, b"buffered").expect("buffered write");
            assert_complete(&root, id, b"buffered");
            let id = Uuid::now_v7();
            Upload::start(&root, id).finish(b"upload").expect("upload");
            assert_complete(&root, id, b"upload");
            let id = Uuid::now_v7();
            let owner = resources(&root);
            owner.persist_file_artifact_owned(&manifest(id, b"persisted"), b"persisted").expect("persist");
            // The files are still held, the lock is not.
            write(&root, b"meanwhile").expect("write before the decision of the database");
            close(&owner, true);
            assert_complete(&root, id, b"persisted");
        }
    }

    #[test]
    fn two_uploads_that_both_create_the_store_succeed() {
        let base = tempfile::tempdir().expect("tempdir");
        let root = workspace(&base);
        let (one, two) = (Uuid::now_v7(), Uuid::now_v7());
        let first = Upload::start(&root, one);
        let second = Upload::start(&root, two);
        let during = write(&root, b"during").expect("a buffered write during the uploads");
        second.finish(b"two").expect("second upload");
        first.finish(b"one").expect("first upload");
        assert_complete(&root, one, b"one");
        assert_complete(&root, two, b"two");
        assert_complete(&root, during, b"during");
        assert_eq!(names(&root.join(HANDSHAKE_DIR)), [ARTIFACT_STORE_LOCK, ARTIFACTS_DIR]);
    }

    #[test]
    fn a_rollback_leaves_the_folders_of_a_running_write() {
        let base = tempfile::tempdir().expect("tempdir");
        let root = workspace(&base);
        let (one, two) = (Uuid::now_v7(), Uuid::now_v7());
        let first = Upload::start(&root, one);
        let second = Upload::start(&root, two);
        let error = first.fail().expect_err("an empty upload");
        assert!(matches!(&error, ArtifactError::Io(inner) if inner.kind() == io::ErrorKind::InvalidData), "{error:?}");
        assert_gone(&folder(&root, one));
        second.finish(b"two").expect("second upload");
        assert_complete(&root, two, b"two");

        let owner = resources(&root);
        let id = Uuid::now_v7();
        owner.persist_file_artifact_owned(&manifest(id, b"rolled back"), b"rolled back").expect("persist");
        close(&owner, false);
        assert_gone(&folder(&root, id));
        assert_eq!(names(&artifact_store_root(&root).join("L1")), [two.to_string()]);
    }

    #[test]
    fn a_rollback_does_not_disturb_a_second_writer_of_the_same_artifact() {
        let base = tempfile::tempdir().expect("tempdir");
        let root = workspace(&base);
        let id = Uuid::now_v7();
        let first = Upload::start(&root, id);
        let second = Upload::start(&root, id);
        first.fail().expect_err("an empty upload");
        second.finish(b"second").expect("the second writer keeps its folder");
        assert_complete(&root, id, b"second");

        // The rollback asks for deletion of the folder while the other writer opens it.
        for _ in 0..40 {
            let id = Uuid::now_v7();
            let failing = Upload::start(&root, id);
            let writer = {
                let root = root.clone();
                std::thread::spawn(move || write_file_artifact(&root, &manifest(id, b"kept"), b"kept"))
            };
            failing.fail().expect_err("an empty upload");
            writer.join().expect("writer").expect("the other write succeeds");
            assert_complete(&root, id, b"kept");
        }
    }

    #[test]
    fn a_link_in_the_store_is_refused() {
        let base = tempfile::tempdir().expect("tempdir");
        for depth in 1..=4 {
            let root = workspace(&base).join(depth.to_string());
            let outside = base.path().join(format!("outside-{depth}"));
            fs::create_dir_all(&outside).expect("outside");
            let id = Uuid::now_v7();
            let link: PathBuf = [HANDSHAKE_DIR, ARTIFACTS_DIR, "L1", &id.to_string()].iter().take(depth).collect();
            let link = root.join(link);
            fs::create_dir_all(link.parent().expect("parent")).expect("folders above the link");
            link_folder(&link, &outside);
            write_file_artifact(&root, &manifest(id, b"buffered"), b"buffered").expect_err("buffered write");
            runtime()
                .block_on(write_file_artifact_streaming(&root, spec(id),
                    futures_util::stream::iter([Ok::<_, io::Error>(b"upload".to_vec())])))
                .expect_err("upload");
            remove_file_artifact(&root, ArtifactLayer::L1, id).expect_err("removal");
            assert!(names(&outside).is_empty(), "nothing went through the link at depth {depth}");
        }
    }

    #[test]
    fn a_foreign_object_in_place_of_the_lock_is_an_error_at_once() {
        let base = tempfile::tempdir().expect("tempdir");
        let root = workspace(&base);
        let outside = base.path().join("outside");
        fs::create_dir_all(&outside).expect("outside");
        fs::write(outside.join("file"), b"foreign").expect("foreign file");
        let handshake = root.join(HANDSHAKE_DIR);
        fs::create_dir_all(&handshake).expect("store");
        let lock = handshake.join(ARTIFACT_STORE_LOCK);
        let refused = || {
            let started = Instant::now();
            let error = write(&root, b"payload").expect_err("no lock");
            assert!(error.to_string().contains("is not the lock file of the artifact store"), "{error}");
            assert!(started.elapsed() < ARTIFACT_STORE_WAIT);
        };
        fs::create_dir(&lock).expect("folder");
        refused();
        fs::remove_dir(&lock).expect("remove folder");
        link_folder(&lock, &outside);
        refused();
        fs::remove_dir(&lock).expect("remove link");
        fs::hard_link(outside.join("file"), &lock).expect("second name");
        refused();
        fs::remove_file(&lock).expect("remove second name");
        assert_eq!(fs::read(outside.join("file")).expect("foreign file"), b"foreign");
        write(&root, b"payload").expect("the next write creates the lock");
    }

    #[test]
    fn a_write_waits_for_the_lock_of_another_process() {
        let base = tempfile::tempdir().expect("tempdir");
        let root = workspace(&base);
        write(&root, b"first").expect("creates the lock");
        let lock = root.join(HANDSHAKE_DIR).join(ARTIFACT_STORE_LOCK);
        let other = OtherProcess::start(&root, Some(&lock));
        let writer = {
            let root = root.clone();
            std::thread::spawn(move || write(&root, b"second"))
        };
        std::thread::sleep(Duration::from_millis(300));
        assert!(!writer.is_finished(), "the write waits");
        drop(other);
        writer.join().expect("writer").expect("the write goes on after the other process ended");
    }

    #[test]
    fn a_lock_that_stays_taken_is_named_in_the_error() {
        let base = tempfile::tempdir().expect("tempdir");
        let root = workspace(&base);
        write(&root, b"first").expect("creates the lock");
        let lock = root.join(HANDSHAKE_DIR).join(ARTIFACT_STORE_LOCK);
        let held = fs::OpenOptions::new().read(true).share_mode(0).open(&lock).expect("hold the lock");
        let started = Instant::now();
        let id = Uuid::now_v7();
        let error = write_file_artifact(&root, &manifest(id, b"second"), b"second").expect_err("the lock stays taken");
        assert!(started.elapsed() >= ARTIFACT_STORE_WAIT);
        assert!(error.to_string().contains(ARTIFACT_STORE_LOCK) && error.to_string().contains("still in use"), "{error}");
        assert_gone(&folder(&root, id));
        drop(held);
        write(&root, b"third").expect("the next write succeeds");
    }

    /// Red without `pause`: the only worker thread sleeps, and the second task waits with it.
    #[test]
    fn a_write_that_waits_does_not_stop_the_other_tasks_of_the_runtime() {
        let base = tempfile::tempdir().expect("tempdir");
        let root = workspace(&base);
        write(&root, b"first").expect("creates the lock");
        let lock = root.join(HANDSHAKE_DIR).join(ARTIFACT_STORE_LOCK);
        let held = fs::OpenOptions::new().read(true).share_mode(0).open(&lock).expect("hold the lock");
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().expect("runtime");
        let (entered, started) = mpsc::channel();
        let writer = {
            let root = root.clone();
            runtime.spawn(async move {
                entered.send(()).expect("started");
                write(&root, b"second")
            })
        };
        started.recv_timeout(Duration::from_secs(30)).expect("the write starts");
        let (ran, other) = mpsc::channel();
        runtime.spawn(async move { ran.send(()).expect("ran"); });
        other.recv_timeout(ARTIFACT_STORE_WAIT / 2).expect("the other task runs meanwhile");
        assert!(!writer.is_finished(), "the write still waits");
        drop(held);
        runtime.block_on(writer).expect("writer").expect("the write goes on");
    }

    /// `main` runs the backend in a LocalSet, where tokio refuses `block_in_place` with a panic.
    #[test]
    fn a_write_can_wait_inside_a_local_set() {
        let base = tempfile::tempdir().expect("tempdir");
        let root = workspace(&base);
        write(&root, b"first").expect("creates the lock");
        let lock = root.join(HANDSHAKE_DIR).join(ARTIFACT_STORE_LOCK);
        let held = fs::OpenOptions::new().read(true).share_mode(0).open(&lock).expect("hold the lock");
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(held);
        });
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().expect("runtime");
        runtime
            .block_on(tokio::task::LocalSet::new().run_until(async {
                tokio::task::spawn_local(async move { write(&root, b"second") }).await
            }))
            .expect("no panic")
            .expect("the write goes on");
        release.join().expect("release");
    }

    #[test]
    fn no_folder_on_the_way_can_be_renamed_during_an_upload() {
        let base = tempfile::tempdir().expect("tempdir");
        let root = workspace(&base);
        let id = Uuid::now_v7();
        let upload = Upload::start(&root, id);
        for path in folder(&root, id).ancestors().take(5) {
            fs::rename(path, base.path().join("stolen")).expect_err("a held folder");
        }
        fs::write(root.join("notes.txt"), b"mine").expect("others still write in the workspace");
        upload.finish(b"upload").expect("upload");
        assert_complete(&root, id, b"upload");
    }

    #[test]
    fn a_payload_cannot_be_changed_before_its_manifest() {
        let base = tempfile::tempdir().expect("tempdir");
        let root = workspace(&base);
        let foreign = base.path().join("foreign");
        fs::write(&foreign, b"foreign").expect("foreign file");
        let (reached, phases) = mpsc::channel();
        let hook = publication_test_hook::install(move |phase, paths| {
            assert_eq!(phase, Phase::PayloadPublished);
            let payload = paths.final_dir.join("payload");
            fs::OpenOptions::new().write(true).open(&payload).expect_err("write");
            fs::rename(&foreign, &payload).expect_err("replace");
            fs::remove_file(&payload).expect_err("remove");
            fs::rename(&paths.final_dir, paths.parent.join("stolen")).expect_err("rename the folder");
            reached.send(()).expect("phase");
        });
        let id = write(&root, b"payload").expect("write");
        drop(hook);
        assert_eq!(phases.try_iter().count(), 1);
        assert_complete(&root, id, b"payload");
    }

    #[test]
    fn a_write_that_fails_leaves_nothing_behind() {
        let base = tempfile::tempdir().expect("tempdir");
        let root = workspace(&base);
        let id = Uuid::now_v7();
        let error = write_file_artifact(&root, &manifest(id, b"other"), b"payload").expect_err("wrong hash");
        assert!(matches!(error, ArtifactError::ContentHashMismatch), "{error:?}");
        let error = Upload::start(&root, id).finish(&[7; 65]).expect_err("too large");
        assert!(matches!(error, ArtifactError::SizeLimitExceeded { .. }), "{error:?}");
        assert_gone(&folder(&root, id));

        let entered = Arc::new(tokio::sync::Notify::new());
        let signal = Arc::clone(&entered);
        let never = futures_util::stream::poll_fn(move |_| {
            signal.notify_one();
            std::task::Poll::<Option<Result<Vec<u8>, io::Error>>>::Pending
        });
        runtime().block_on(async {
            tokio::select! {
                _ = entered.notified() => {}
                result = write_file_artifact_streaming(&root, spec(id), never) => panic!("{result:?}"),
            }
        });
        // A cancelled upload removes its file too.
        assert_gone(&folder(&root, id));
        assert!(names(&artifact_store_root(&root).join("L1")).is_empty());
        let started = Instant::now();
        write_file_artifact(&root, &manifest(id, b"payload"), b"payload").expect("the same id is free");
        assert!(started.elapsed() < ARTIFACT_STORE_WAIT);
        let error = write_file_artifact(&root, &manifest(id, b"again"), b"again").expect_err("write-once");
        assert!(matches!(&error, ArtifactError::Io(inner) if inner.kind() == io::ErrorKind::AlreadyExists), "{error:?}");
        assert_complete(&root, id, b"payload");
        fs::rename(&root, base.path().join("moved")).expect("no handle is left in the workspace");
    }

    fn pack(text: &str) -> Vec<ArtifactWriteEntry> {
        ["AGENTS.md", "docs/START.md"]
            .map(|path| ArtifactWriteEntry { rel_path: path.into(), bytes: text.as_bytes().to_vec() })
            .into()
    }

    /// The governance pack has files directly in its export folder and exports into a filled one.
    #[test]
    fn an_export_into_a_filled_folder_replaces_only_its_own_files() {
        let base = tempfile::tempdir().expect("tempdir");
        let export_root = base.path().join("outer").join("pack");
        assert_eq!(materialize_local_dir(&export_root, &pack("one"), false).expect("first export"), ["AGENTS.md", "docs/START.md"]);
        fs::write(export_root.join("own.txt"), b"own").expect("a file of the user");
        let error = materialize_local_dir(&export_root, &pack("two"), false).expect_err("nothing is replaced");
        assert!(matches!(&error, ArtifactError::Io(inner) if inner.kind() == io::ErrorKind::AlreadyExists), "{error:?}");
        assert_eq!(fs::read(export_root.join("AGENTS.md")).expect("AGENTS.md"), b"one");

        let held = fs::OpenOptions::new().read(true).share_mode(1).open(export_root.join("AGENTS.md")).expect("hold");
        materialize_local_dir(&export_root, &pack("two"), true).expect_err("the old file is in use");
        drop(held);
        assert_eq!(fs::read(export_root.join("AGENTS.md")).expect("the old file stays"), b"one");

        // An ordinary reader does not stop the replacement.
        let reader = fs::File::open(export_root.join("AGENTS.md")).expect("reader");
        materialize_local_dir(&export_root, &pack("three"), true).expect("export again");
        drop(reader);
        for name in ["AGENTS.md", "docs/START.md"] {
            assert_eq!(fs::read(export_root.join(name)).expect(name), b"three");
        }
        assert_eq!(fs::read(export_root.join("own.txt")).expect("own.txt"), b"own");
        assert_eq!(names(&export_root), ["AGENTS.md", "docs", "own.txt"], "no store and no temporary file");
    }

    #[test]
    fn an_export_does_not_follow_a_linked_folder() {
        let base = tempfile::tempdir().expect("tempdir");
        let export_root = base.path().join("pack");
        let outside = base.path().join("outside");
        fs::create_dir_all(&export_root).expect("export folder");
        fs::create_dir_all(&outside).expect("outside");
        link_folder(&export_root.join("docs"), &outside);
        for overwrite in [false, true] {
            materialize_local_dir(&export_root, &pack("text"), overwrite).expect_err("the linked folder");
            assert!(names(&outside).is_empty());
            fs::remove_file(export_root.join("AGENTS.md")).expect("the file before the link");
        }
    }

    #[test]
    fn two_exports_into_one_parent_run_together() {
        let base = tempfile::tempdir().expect("tempdir");
        let parent = base.path().to_path_buf();
        let second = Arc::new(Mutex::new(None));
        let hook = {
            let (parent, second) = (parent.clone(), Arc::clone(&second));
            publication_test_hook::install(move |phase, _| {
                if phase == Phase::BeforePublish {
                    let parent = parent.clone();
                    let result = std::thread::spawn(move || materialize_local_dir_published(&parent.join("two"), &pack("two")))
                        .join().expect("second export");
                    *second.lock().expect("result") = Some(result.is_ok());
                }
            })
        };
        materialize_local_dir_published(&parent.join("one"), &pack("one")).expect("first export");
        drop(hook);
        assert_eq!(*second.lock().expect("result"), Some(true));
        assert_eq!(names(&parent), ["one", "two"]);
    }

    #[test]
    fn an_export_whose_target_appears_meanwhile_leaves_no_temporary_folder() {
        let base = tempfile::tempdir().expect("tempdir");
        let hook = publication_test_hook::install(|phase, paths| {
            if phase == Phase::BeforePublish { fs::create_dir(&paths.final_dir).expect("target appears"); }
        });
        let error = materialize_local_dir_published(&base.path().join("pack"), &pack("text")).expect_err("target exists");
        drop(hook);
        assert!(matches!(&error, ArtifactError::Io(inner) if inner.kind() == io::ErrorKind::AlreadyExists), "{error:?}");
        assert_eq!(names(base.path()), ["pack"]);
        assert!(names(&base.path().join("pack")).is_empty());
    }

    #[test]
    fn a_single_file_is_written_and_replaced_directly_in_its_root() {
        let base = tempfile::tempdir().expect("tempdir");
        let root = workspace(&base);
        write_file_atomic(&root, &root.join("report.json"), b"one", false).expect("new file");
        write_file_atomic(&root, &root.join("report.json"), b"two", true).expect("replaced file");
        write_file_atomic(&root, &root.join("deep/er/file"), b"deep", true).expect("new folders");
        assert_eq!(fs::read(root.join("report.json")).expect("report"), b"two");
        let error = write_file_atomic(&root, &base.path().join("outside.json"), b"x", true).expect_err("outside");
        assert!(matches!(error, ArtifactError::RootEscape { .. }), "{error:?}");
        assert_eq!(names(&root), ["deep", "report.json"], "no store outside of artifact writes");
    }

    #[test]
    fn a_folder_artifact_is_complete_and_refuses_a_link() {
        let base = tempfile::tempdir().expect("tempdir");
        let root = workspace(&base);
        let entries = pack("text");
        let (index, size) = compute_entries_index(&entries, &[]).expect("index");
        let folder_manifest = |id| ArtifactManifest {
            content_hash: bundle_index_content_hash(&bundle_index_json(&index).expect("index json")),
            size_bytes: size,
            ..manifest(id, b"")
        };
        let id = Uuid::now_v7();
        write_dir_artifact(&root, &folder_manifest(id), &entries).expect("folder artifact");
        assert_eq!(names(&folder(&root, id)), ["artifact.json", "payload"]);
        assert_eq!(fs::read(folder(&root, id).join("payload/docs/START.md")).expect("nested file"), b"text");

        let (id, outside) = (Uuid::now_v7(), base.path().join("outside"));
        fs::create_dir_all(&outside).expect("outside");
        fs::create_dir_all(folder(&root, id).join("payload")).expect("payload folder");
        link_folder(&folder(&root, id).join("payload/docs"), &outside);
        write_dir_artifact(&root, &folder_manifest(id), &entries).expect_err("the linked folder");
        assert!(names(&outside).is_empty());
        assert!(!folder(&root, id).join(ARTIFACT_MANIFEST_FILENAME).exists());
    }

    #[test]
    fn a_removal_takes_everything_or_nothing_and_follows_no_link() {
        let base = tempfile::tempdir().expect("tempdir");
        let root = workspace(&base);
        let id = write(&root, b"payload").expect("write");
        let outside = base.path().join("outside");
        fs::create_dir_all(&outside).expect("outside");
        fs::write(outside.join("file"), b"foreign").expect("foreign file");
        fs::create_dir(folder(&root, id).join("nested")).expect("nested folder");
        link_folder(&folder(&root, id).join("nested/link"), &outside);

        let reader = fs::File::open(folder(&root, id).join("payload")).expect("reader");
        remove_file_artifact(&root, ArtifactLayer::L1, id).expect_err("a file is in use");
        drop(reader);
        assert_eq!(names(&folder(&root, id)), ["artifact.json", "nested", "payload"]);

        remove_file_artifact(&root, ArtifactLayer::L1, id).expect("removal");
        assert_gone(&folder(&root, id));
        assert_eq!(fs::read(outside.join("file")).expect("foreign file"), b"foreign");
        remove_file_artifact(&root, ArtifactLayer::L1, id).expect("a missing artifact is no error");
    }
}

#[cfg(windows)]
async fn write_file_artifact_streaming_owned_legacy<S, B, E>(
    spec: StreamingFileArtifactSpec,
    mut stream: S,
    flight: &LegacyArtifactPhysicalFlight,
    custody_root: PathBuf,
) -> Result<ArtifactManifest, ArtifactError>
where
    S: futures_util::Stream<Item = Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
    E: std::fmt::Display,
{
    if matches!(spec.classification, ArtifactClassification::High) && spec.retention_ttl_days.is_none() {
        return Err(ArtifactError::MissingRetentionTtlDays {
            artifact_id: spec.artifact_id, kind: ArtifactPayloadKind::File,
        });
    }
    if spec.max_bytes == 0 {
        return Err(ArtifactError::SizeLimitExceeded { limit_bytes: 0, observed_bytes: 0 });
    }
    let relative_root = flight.target_relative
        .join(native_artifact_custody::Custody::artifact_relative(spec.layer, spec.artifact_id));
    let temp = relative_root.join(format!(".hsk_tmp_{}", Uuid::now_v7()));
    let (folder, open_temp) = (relative_root.clone(), temp.clone());
    run_legacy_blocking_io(flight, move |native| {
        native.acquire(&custody_root)?;
        native.legacy_create_stream_file(&folder, &open_temp)
    }).await?;
    let mut hasher = Sha256::new();
    let mut observed = 0u64;
    while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
        let chunk = chunk.map_err(|error| ArtifactError::Stream(error.to_string()))?;
        let bytes = chunk.as_ref();
        let next = observed.saturating_add(bytes.len() as u64);
        if next > spec.max_bytes {
            return Err(ArtifactError::SizeLimitExceeded { limit_bytes: spec.max_bytes, observed_bytes: next });
        }
        hasher.update(bytes);
        let owned_bytes = bytes.to_vec();
        let write_temp = temp.clone();
        run_legacy_blocking_io(flight, move |native| {
            native.legacy_write_stream_chunk(&write_temp, &owned_bytes)
        }).await?;
        observed = next;
    }
    if observed == 0 {
        return Err(ArtifactError::Io(io::Error::new(io::ErrorKind::InvalidData, "empty payload stream")));
    }
    let manifest = ArtifactManifest {
        artifact_id: spec.artifact_id,
        layer: spec.layer,
        kind: ArtifactPayloadKind::File,
        mime: spec.mime,
        filename_hint: spec.filename_hint,
        created_at: Utc::now(),
        created_by_job_id: spec.created_by_job_id,
        source_entity_refs: spec.source_entity_refs,
        source_artifact_refs: spec.source_artifact_refs,
        content_hash: hex::encode(hasher.finalize()),
        size_bytes: observed,
        classification: spec.classification,
        exportable: spec.exportable,
        retention_ttl_days: spec.retention_ttl_days,
        pinned: spec.pinned,
        hash_basis: None,
        hash_exclude_paths: Vec::new(),
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
    run_legacy_blocking_io(flight, move |native| {
        native.legacy_publish_stream(&relative_root, &temp, &manifest_bytes)
    }).await?;
    Ok(manifest)
}

pub async fn write_file_artifact_streaming<S, B, E>(
    root: &Path, spec: StreamingFileArtifactSpec, stream: S,
) -> Result<ArtifactManifest, ArtifactError>
where
    S: futures_util::Stream<Item = Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
    E: std::fmt::Display,
{
    #[cfg(windows)]
    {
        let (mut flight, custody_root) = LegacyArtifactPhysicalFlight::prepare(root)?;
        let outcome = write_file_artifact_streaming_owned_legacy(spec, stream, &flight, custody_root).await;
        flight.finish(outcome)
    }
    #[cfg(not(windows))]
    {
        write_file_artifact_streaming_inner(root, spec, stream).await
    }
}

/// Writes the manifest of an artifact whose payload already lies in `artifact_root`.
pub fn write_artifact_manifest_atomic(artifact_root: &Path, manifest: &ArtifactManifest)
    -> Result<(), ArtifactError> {
    fs::metadata(artifact_root)?;
    #[cfg(windows)]
    {
        let bytes = serde_json::to_vec_pretty(manifest)?;
        with_artifact_custody(artifact_root, |native, folder| native.write_artifact(folder, &[], &bytes))
    }
    #[cfg(not(windows))]
    {
        write_artifact_manifest_atomic_inner(artifact_root, manifest)
    }
}

/// Write-once: a payload or manifest that exists is never replaced.
pub fn write_file_artifact(workspace_root: &Path, manifest: &ArtifactManifest, payload: &[u8])
    -> Result<(), ArtifactError> {
    check_retention(manifest)?;
    check_payload_hash(manifest, payload)?;
    #[cfg(windows)]
    {
        let bytes = serde_json::to_vec_pretty(manifest)?;
        with_artifact_custody(workspace_root, |native, workspace| {
            let folder = workspace.join(native_artifact_custody::Custody::artifact_relative(manifest.layer, manifest.artifact_id));
            native.write_artifact(&folder, &[(PathBuf::from("payload"), payload)], &bytes)
        })
    }
    #[cfg(not(windows))]
    {
        let artifact_root = artifact_root_dir(workspace_root, manifest.layer, manifest.artifact_id);
        fs::create_dir_all(&artifact_root)?;
        write_file_atomic_inner(&artifact_root, &artifact_root.join("payload"), payload, false)?;
        write_artifact_manifest_atomic_inner(&artifact_root, manifest)
    }
}

/// Remove one artifact (payload + manifest + its directory). This is the compensating action a
/// caller takes when the catalog write that should have referenced a freshly written artifact
/// fails or dedups to an existing row. It attempts to remove the unreferenced payload;
/// cleanup errors propagate to the caller. Refuses anything outside the artifact store root.
/// On Windows a file that is in use stops the removal before anything is removed.
pub fn remove_file_artifact(workspace_root: &Path, layer: ArtifactLayer, artifact_id: Uuid)
    -> Result<(), ArtifactError> {
    #[cfg(windows)]
    {
        with_artifact_custody(workspace_root, |native, workspace|
            native.remove_artifact(&workspace.join(native_artifact_custody::Custody::artifact_relative(layer, artifact_id))))
    }
    #[cfg(not(windows))]
    {
        let store_root = fs::canonicalize(artifact_store_root(workspace_root))?;
        let artifact_root = artifact_root_dir(workspace_root, layer, artifact_id);
        if !artifact_root.exists() {
            return Ok(());
        }
        let artifact_root_canon = fs::canonicalize(&artifact_root)?;
        if !artifact_root_canon.starts_with(&store_root) {
            return Err(ArtifactError::RootEscape {
                path: artifact_root_canon.to_string_lossy().to_string(),
            });
        }
        fs::remove_dir_all(&artifact_root_canon)?;
        Ok(())
    }
}

pub fn write_dir_artifact(workspace_root: &Path, manifest: &ArtifactManifest, entries: &[ArtifactWriteEntry])
    -> Result<(), ArtifactError> {
    check_retention(manifest)?;
    // Validate hash fields match entries (structural hashing).
    let (index, total_size) = compute_entries_index(entries, &manifest.hash_exclude_paths)?;
    let index_json = bundle_index_json(&index)?;
    if manifest.content_hash != bundle_index_content_hash(&index_json) || manifest.size_bytes != total_size {
        return Err(ArtifactError::ContentHashMismatch);
    }
    // Deterministic write order: lexicographic by relative path.
    let mut files = folder_files(entries)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    #[cfg(windows)]
    {
        for file in &mut files { file.0 = Path::new("payload").join(&file.0); }
        let bytes = serde_json::to_vec_pretty(manifest)?;
        with_artifact_custody(workspace_root, |native, workspace| {
            let folder = workspace.join(native_artifact_custody::Custody::artifact_relative(manifest.layer, manifest.artifact_id));
            native.create_folder(&folder.join("payload"))?;
            native.write_artifact(&folder, &files, &bytes)
        })
    }
    #[cfg(not(windows))]
    {
        let artifact_root = artifact_root_dir(workspace_root, manifest.layer, manifest.artifact_id);
        let payload_root = artifact_root.join("payload");
        fs::create_dir_all(&payload_root)?;
        for (relative, bytes) in &files {
            write_file_atomic_inner(&payload_root, &payload_root.join(relative), bytes, false)?;
        }
        write_artifact_manifest_atomic_inner(&artifact_root, manifest)
    }
}

pub fn read_artifact_manifest(
    workspace_root: &Path,
    layer: ArtifactLayer,
    artifact_id: Uuid,
) -> Result<ArtifactManifest, ArtifactError> {
    let artifact_root = artifact_root_dir(workspace_root, layer, artifact_id);
    let manifest_path = artifact_root.join(ARTIFACT_MANIFEST_FILENAME);
    let raw = fs::read_to_string(&manifest_path)?;
    let manifest: ArtifactManifest = serde_json::from_str(&raw)?;
    Ok(manifest)
}

/// Read the raw payload bytes of a single-file artifact, fail-closed on a missing payload or a
/// content-hash / size mismatch against the manifest. This is the byte-fetch READ counterpart to
/// [`write_file_artifact`]: it reuses the same manifest-vs-payload validation as
/// [`validate_artifact_content_hash`] (file case) but returns the verified bytes so a runtime
/// surface (the Posekit source-image viewport, the Studio placed-asset resolver, the CKC asset
/// viewport) can display the REAL stored payload. Directory (bundle) artifacts are rejected
/// here — this reader serves the single `payload` file case only; callers needing bundle bytes
/// must enumerate the payload directory themselves. Never returns a fabricated or partial body:
/// any hash/size drift is a hard [`ArtifactError::ContentHashMismatch`].
///
/// Ported from `feat/WP-CKC-posekit-overhaul` (MT-043) onto the SurrealDB tree; the function is
/// storage-agnostic and identical in contract to the reference implementation.
pub fn read_file_artifact(
    workspace_root: &Path,
    layer: ArtifactLayer,
    artifact_id: Uuid,
) -> Result<Vec<u8>, ArtifactError> {
    let manifest = read_artifact_manifest(workspace_root, layer, artifact_id)?;
    read_file_artifact_with_manifest(workspace_root, &manifest)
}

/// Same contract as [`read_file_artifact`] for a caller that already holds the manifest and must
/// not pay a second manifest read (the media byte route cross-checks the manifest against the
/// catalog row before deciding whether to touch the payload at all).
pub fn read_file_artifact_with_manifest(
    workspace_root: &Path,
    manifest: &ArtifactManifest,
) -> Result<Vec<u8>, ArtifactError> {
    let artifact_root = artifact_root_dir(workspace_root, manifest.layer, manifest.artifact_id);
    let payload_path = artifact_root.join("payload");
    let meta = fs::metadata(&payload_path)?;
    if !meta.is_file() {
        // A directory (bundle) or other resolved non-file payload is not byte-servable.
        // Metadata follows symlinks; the resolved file still requires size and hash checks.
        return Err(ArtifactError::InvalidRelPath {
            path: payload_path.to_string_lossy().to_string(),
        });
    }
    if meta.len() != manifest.size_bytes {
        // Cheap pre-check: refuse before reading a payload whose on-disk size already disagrees
        // with the manifest (a torn write or truncated copy). The full hash check below still
        // runs for the equal-size case.
        return Err(ArtifactError::ContentHashMismatch);
    }

    let bytes = fs::read(&payload_path)?;
    if sha256_hex(&bytes) != manifest.content_hash || bytes.len() as u64 != manifest.size_bytes {
        return Err(ArtifactError::ContentHashMismatch);
    }
    Ok(bytes)
}

pub fn validate_artifact_content_hash(
    workspace_root: &Path,
    layer: ArtifactLayer,
    artifact_id: Uuid,
) -> Result<(), ArtifactError> {
    let manifest = read_artifact_manifest(workspace_root, layer, artifact_id)?;
    let artifact_root = artifact_root_dir(workspace_root, layer, artifact_id);

    let payload_path = artifact_root.join("payload");
    let meta = fs::metadata(&payload_path)?;
    if meta.is_file() {
        let bytes = fs::read(payload_path)?;
        if sha256_hex(&bytes) != manifest.content_hash
            || bytes.len() as u64 != manifest.size_bytes
        {
            return Err(ArtifactError::ContentHashMismatch);
        }
        return Ok(());
    }

    if !meta.is_dir() {
        return Err(ArtifactError::InvalidRelPath {
            path: payload_path.to_string_lossy().to_string(),
        });
    }

    let payload_root = payload_path;
    let mut entries: Vec<ArtifactWriteEntry> = Vec::new();
    collect_dir_entries(&payload_root, &payload_root, &mut entries)?;
    let (index, total_size) = compute_entries_index(&entries, &manifest.hash_exclude_paths)?;
    let index_json = bundle_index_json(&index)?;
    let computed = bundle_index_content_hash(&index_json);
    if computed != manifest.content_hash || total_size != manifest.size_bytes {
        return Err(ArtifactError::ContentHashMismatch);
    }
    Ok(())
}

fn collect_dir_entries(
    root: &Path,
    dir: &Path,
    out: &mut Vec<ArtifactWriteEntry>,
) -> Result<(), ArtifactError> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        if ty.is_symlink() {
            return Err(ArtifactError::InvalidRelPath {
                path: entry.path().to_string_lossy().to_string(),
            });
        }
        let path = entry.path();
        if ty.is_dir() {
            collect_dir_entries(root, &path, out)?;
            continue;
        }
        if !ty.is_file() {
            continue;
        }
        let rel = path
            .strip_prefix(root)
            .map_err(|_| ArtifactError::InvalidRelPath {
                path: path.to_string_lossy().to_string(),
            })?;
        let rel = normalize_rel_path(&rel.to_string_lossy());
        let bytes = fs::read(&path)?;
        out.push(ArtifactWriteEntry {
            rel_path: rel,
            bytes,
        });
    }
    Ok(())
}

pub fn normalize_materialized_path(path: &str) -> Result<String, ArtifactError> {
    let rel = normalize_rel_path(path);
    if rel.is_empty() || rel.contains(':') || rel.starts_with('/') {
        return Err(ArtifactError::InvalidRelPath { path: rel });
    }
    if rel.split('/').any(|c| c == "..") {
        return Err(ArtifactError::PathTraversalBlocked { path: rel });
    }
    Ok(rel)
}

