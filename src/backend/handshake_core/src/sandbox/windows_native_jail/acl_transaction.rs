use std::{
    ffi::c_void,
    fs::{self, File, OpenOptions},
    io::Write,
    os::windows::fs::OpenOptionsExt,
    os::windows::io::AsRawHandle,
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use windows_sys::{
    core::PWSTR,
    Win32::{
        Foundation::{
            CloseHandle, LocalFree, ERROR_SHARING_VIOLATION, ERROR_SUCCESS, HANDLE, HLOCAL,
            WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
                ConvertStringSidToSidW, GetNamedSecurityInfoW, GetSecurityInfo, SetSecurityInfo, SetEntriesInAclW,
                SetNamedSecurityInfoW, EXPLICIT_ACCESS_W, GRANT_ACCESS, REVOKE_ACCESS, SE_FILE_OBJECT,
                TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
            },
            ACL, DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::{
            FileIdInfo, FileAttributeTagInfo, FILE_ATTRIBUTE_TAG_INFO, FILE_ATTRIBUTE_REPARSE_POINT,
            GetFileInformationByHandleEx, GetFinalPathNameByHandleW, GetLongPathNameW, MoveFileExW, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
            FILE_ID_INFO, FILE_SHARE_READ, FILE_SHARE_WRITE, MOVEFILE_REPLACE_EXISTING,
            MOVEFILE_WRITE_THROUGH,
        },
        System::Threading::{CreateMutexExW, CreateMutexW, ReleaseMutex, WaitForSingleObject},
    },
};

use super::restricted_appcontainer::StartupCancellation;

const ACL_JOURNAL_SCHEMA_VERSION: u32 = 2;
const ACL_JOURNAL_DIR: &str = "acl-journals";
/// FILE_WRITE_DATA / FILE_ADD_FILE: a ReadWrite bind mask carries it, read-only masks do not.
const FILE_WRITE_DATA_MASK: u32 = 0x0002;
const DETACHED_PROFILE_PREFIX: &str = "handshake.mt046.";
const ATTACHED_PROFILE_PREFIX: &str = "handshake.native.attached.";

static APP_CONTAINER_PROFILE_API_LOCK: Mutex<()> = Mutex::new(());
static APP_CONTAINER_ACL_API_LOCK: Mutex<()> = Mutex::new(());
static ACL_GRANT_STAGE_DETAIL: Mutex<String> = Mutex::new(String::new());
/// Remembers only a success: a recovery that ended at the limit of one start must not refuse the
/// next start.
static DEFAULT_ACL_RECOVERY: OnceLock<()> = OnceLock::new();
static DEFAULT_ACL_RECOVERY_STAGE: AtomicU8 = AtomicU8::new(0);
const PROFILE_API_MUTEX_NAME: &str = "Local\\Handshake.AppContainerProfileApi";
const PROFILE_API_MUTEX_TIMEOUT_MS: u32 = 5_000;
/// A start with its own limit looks this often whether the limit came or the start was cancelled.
const STARTUP_LOCK_WAIT_SLICE: Duration = Duration::from_millis(50);
const LOCK_WAIT_REPORT_EVERY: Duration = Duration::from_secs(30);
/// MUTEX_MODIFY_STATE | SYNCHRONIZE
const ACL_CHANGE_MUTEX_ACCESS: u32 = 0x0010_0001;
/// ACE_HEADER flag of an entry that comes from a parent folder.
const INHERITED_ACE_FLAG: u8 = 0x10;

/// How long one change of access lists or journals waits for the other changes of this user. The
/// changes of all folders wait for each other, so a long change on one folder delays the others.
#[derive(Clone, Debug)]
pub(super) enum AclLockWait {
    /// An attached start waits until its own limit or its cancellation.
    Startup(Arc<StartupCancellation>),
    Limit(Duration),
    /// A long wait; `report` gets the time waited so far at regular intervals.
    Reported {
        limit: Duration,
        report: fn(Duration),
    },
}

impl AclLockWait {
    /// One attempt of a clean-up that is repeated when it fails.
    pub(super) const CLEANUP: Self = Self::Limit(Duration::from_secs(30));
}

struct NamedMutexGuard {
    handle: HANDLE,
}

impl NamedMutexGuard {
    fn acquire() -> Result<Self, String> {
        let name = to_wide(std::ffi::OsStr::new(PROFILE_API_MUTEX_NAME));
        let handle = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return Err(format!(
                "CreateMutexW for AppContainer profile API serialization failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        Self::wait(handle, "AppContainer profile API", PROFILE_API_MUTEX_TIMEOUT_MS)
    }

    /// Serialize every access-list change and every journal replacement or removal of one
    /// journal folder between all Handshake processes of this user, also across login
    /// sessions. The folder's file identity names the mutex, so another folder never waits.
    /// Lock order: this mutex first, then `APP_CONTAINER_ACL_API_LOCK`. The owning thread may
    /// take it again. An abandoned mutex counts as acquired: each holder reads journals and
    /// access lists after it acquired.
    fn acquire_acl_change(journal_root: &Path, wait: &AclLockWait) -> Result<Self, String> {
        let root = OpenOptions::new()
            .access_mode(0x80)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(journal_root)
            .map_err(|error| {
                format!(
                    "open AppContainer ACL journal directory {}: {error}",
                    journal_root.display()
                )
            })?;
        let identity = identity_from_handle(&root, journal_root)?;
        let name = to_wide(std::ffi::OsStr::new(&format!(
            "Global\\Handshake.AppContainerAclChange.{:016x}.{:032x}",
            identity.volume_serial_number,
            u128::from_be_bytes(identity.file_id)
        )));
        // Only this user, elevated or not, and the system may open the mutex.
        let access = to_wide(std::ffi::OsStr::new(&format!(
            "D:(A;;GA;;;{})(A;;GA;;;SY)",
            super::restricted_appcontainer::current_user_sid_sddl()?
        )));
        let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                access.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        } == 0
        {
            return Err(format!(
                "build access list of the AppContainer ACL change mutex failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let _descriptor = LocalAllocGuard::new(descriptor);
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let handle =
            unsafe { CreateMutexExW(&attributes, name.as_ptr(), 0, ACL_CHANGE_MUTEX_ACCESS) };
        if handle.is_null() {
            return Err(format!(
                "CreateMutexExW for AppContainer ACL change serialization failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        Self::wait_for_change(handle, wait)
    }

    /// A free mutex is acquired also when the limit has already passed.
    fn wait_for_change(handle: HANDLE, wait: &AclLockWait) -> Result<Self, String> {
        let started = Instant::now();
        let mut reports = 0u32;
        let error = loop {
            let left = match wait {
                AclLockWait::Startup(start) if start.is_cancelled() => Duration::ZERO,
                AclLockWait::Startup(_) => STARTUP_LOCK_WAIT_SLICE,
                AclLockWait::Limit(limit) | AclLockWait::Reported { limit, .. } => {
                    limit.saturating_sub(started.elapsed())
                }
            };
            let slice = match wait {
                AclLockWait::Reported { .. } => left.min(LOCK_WAIT_REPORT_EVERY),
                _ => left,
            };
            let slice_ms = u32::try_from(slice.as_millis()).unwrap_or(u32::MAX - 1);
            let result = unsafe { WaitForSingleObject(handle, slice_ms) };
            if result == WAIT_OBJECT_0 || result == WAIT_ABANDONED {
                return Ok(Self { handle });
            }
            if result != WAIT_TIMEOUT {
                break format!(
                    "WaitForSingleObject for AppContainer ACL change mutex failed: {}",
                    std::io::Error::last_os_error()
                );
            }
            if left.is_zero() {
                break match wait {
                    AclLockWait::Startup(_) => format!(
                        "the start ended after {} ms of waiting for another Handshake change of \
                         access lists",
                        started.elapsed().as_millis()
                    ),
                    AclLockWait::Limit(limit) | AclLockWait::Reported { limit, .. } => format!(
                        "cross-process AppContainer ACL change mutex exceeded {} ms",
                        limit.as_millis()
                    ),
                };
            }
            if let AclLockWait::Reported { report, .. } = wait {
                let waited = started.elapsed();
                if waited >= LOCK_WAIT_REPORT_EVERY * (reports + 1) {
                    reports += 1;
                    report(waited);
                }
            }
        };
        unsafe {
            let _ = CloseHandle(handle);
        }
        Err(error)
    }

    fn wait(handle: HANDLE, label: &str, timeout_ms: u32) -> Result<Self, String> {
        let wait = unsafe { WaitForSingleObject(handle, timeout_ms) };
        if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
            Ok(Self { handle })
        } else {
            let error = if wait == WAIT_TIMEOUT {
                format!("cross-process {label} mutex exceeded {timeout_ms} ms")
            } else {
                format!(
                    "WaitForSingleObject for {label} mutex failed: {}",
                    std::io::Error::last_os_error()
                )
            };
            unsafe {
                let _ = CloseHandle(handle);
            }
            Err(error)
        }
    }
}

impl Drop for NamedMutexGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.handle);
            let _ = CloseHandle(self.handle);
        }
    }
}

pub(super) fn default_acl_recovery_stage_name() -> &'static str {
    match DEFAULT_ACL_RECOVERY_STAGE.load(Ordering::Acquire) {
        1 => "journal discovery",
        2 => "journal lock acquisition",
        3 => "journal read and validation",
        4 => "profile SID derivation",
        5 => "ACL grant revocation",
        6 => "AppContainer profile deletion",
        7 => "journal removal",
        _ => "not started",
    }
}

pub(super) fn acl_grant_stage_detail() -> String {
    ACL_GRANT_STAGE_DETAIL
        .lock()
        .map(|detail| detail.clone())
        .unwrap_or_else(|_| "ACL grant diagnostic lock poisoned".to_string())
}

fn clear_acl_grant_stage_detail() {
    if let Ok(mut detail) = ACL_GRANT_STAGE_DETAIL.lock() {
        *detail = "before the first folder".to_string();
    }
}

pub(super) fn set_acl_grant_stage_detail(operation: &str, path: &Path) {
    if let Ok(mut detail) = ACL_GRANT_STAGE_DETAIL.lock() {
        *detail = format!("{operation} for {}", path.display());
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum AclGrantTargetKind {
    File,
    Directory,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct AclGrantTarget {
    pub(super) path: PathBuf,
    pub(super) kind: AclGrantTargetKind,
    pub(super) access_mask: u32,
    #[serde(default)]
    identity: Option<AclObjectIdentity>,
    /// Item-5 Option B: this transaction uses a logon-SID write ACE that Handshake added on this
    /// ReadWrite bind directory. Every user records it, also when another transaction added the
    /// ACE, so the journals name all users and the last one revokes it.
    #[serde(default)]
    logon_grant: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct AclObjectIdentity {
    volume_serial_number: u64,
    file_id: [u8; 16],
}

impl AclGrantTarget {
    pub(super) fn file(path: PathBuf, access_mask: u32) -> Self {
        Self {
            path,
            kind: AclGrantTargetKind::File,
            access_mask,
            identity: None,
            logon_grant: false,
        }
    }

    pub(super) fn directory(path: PathBuf, access_mask: u32) -> Self {
        Self {
            path,
            kind: AclGrantTargetKind::Directory,
            access_mask,
            identity: None,
            logon_grant: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum AclJournalPhase {
    Prepared,
    ProfileCreated,
    GrantsApplied,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct AclGrantJournal {
    schema_version: u32,
    profile_name: String,
    package_sid_sddl: Option<String>,
    /// Logon SID whose ReadWrite-bind grants this transaction recorded (`logon_grant`).
    #[serde(default)]
    logon_sid_sddl: Option<String>,
    phase: AclJournalPhase,
    targets: Vec<AclGrantTarget>,
}

/// What the other journals of a store say about a logon-SID grant on one object.
enum LogonGrantUse {
    Unused,
    UsedElsewhere,
    /// No readable journal records a use, but this one could not be read.
    Unknown(String),
}

#[derive(Clone, Debug)]
struct AclJournalStore {
    root: PathBuf,
    lock_wait: AclLockWait,
}

impl AclJournalStore {
    fn new(root: PathBuf, lock_wait: AclLockWait) -> Self {
        Self { root, lock_wait }
    }

    fn lock_changes(&self) -> Result<NamedMutexGuard, String> {
        fs::create_dir_all(&self.root).map_err(|error| {
            format!(
                "create AppContainer ACL journal directory {}: {error}",
                self.root.display()
            )
        })?;
        NamedMutexGuard::acquire_acl_change(&self.root, &self.lock_wait)
    }

    /// Look for another user of the logon-SID grant on the same object: same logon SID and same
    /// file identity. The caller holds `lock_changes`, so no journal changes during the scan.
    fn logon_grant_use(
        &self,
        own_profile_name: &str,
        identity: &AclObjectIdentity,
        logon: &str,
    ) -> Result<LogonGrantUse, String> {
        let entries = fs::read_dir(&self.root).map_err(|error| {
            format!(
                "read AppContainer ACL journal directory {}: {error}",
                self.root.display()
            )
        })?;
        let mut unreadable = None;
        for entry in entries {
            let path = entry
                .map_err(|error| format!("read AppContainer ACL journal entry: {error}"))?
                .path();
            if path.extension().and_then(|value| value.to_str()) != Some("json")
                || path.file_stem().and_then(|value| value.to_str()) == Some(own_profile_name)
            {
                continue;
            }
            let journal = match fs::read(&path) {
                Ok(bytes) => serde_json::from_slice::<AclGrantJournal>(&bytes)
                    .map_err(|error| error.to_string()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => Err(error.to_string()),
            };
            let journal = match journal {
                Ok(journal) if journal.schema_version == ACL_JOURNAL_SCHEMA_VERSION => journal,
                Ok(journal) => {
                    unreadable = Some(format!(
                        "unsupported schema {} in {}",
                        journal.schema_version,
                        path.display()
                    ));
                    continue;
                }
                Err(error) => {
                    unreadable = Some(format!("cannot read {}: {error}", path.display()));
                    continue;
                }
            };
            let same_logon = journal
                .logon_sid_sddl
                .as_deref()
                .is_some_and(|sid| sid.eq_ignore_ascii_case(logon));
            if same_logon
                && journal
                    .targets
                    .iter()
                    .any(|target| target.logon_grant && target.identity.as_ref() == Some(identity))
            {
                return Ok(LogonGrantUse::UsedElsewhere);
            }
        }
        Ok(unreadable.map_or(LogonGrantUse::Unused, LogonGrantUse::Unknown))
    }

    fn path_for(&self, profile_name: &str) -> PathBuf {
        self.root.join(format!("{profile_name}.json"))
    }

    fn lock_path_for(&self, profile_name: &str) -> PathBuf {
        self.root.join(format!("{profile_name}.lock"))
    }

    fn acquire_lock(&self, profile_name: &str) -> std::io::Result<File> {
        fs::create_dir_all(&self.root)?;
        OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .share_mode(0)
            .open(self.lock_path_for(profile_name))
    }

    fn persist(&self, journal: &AclGrantJournal) -> Result<PathBuf, String> {
        fs::create_dir_all(&self.root).map_err(|error| {
            format!(
                "create AppContainer ACL journal directory {}: {error}",
                self.root.display()
            )
        })?;
        let destination = self.path_for(&journal.profile_name);
        let temporary = self.root.join(format!(
            "{}.{}.tmp",
            journal.profile_name,
            uuid::Uuid::now_v7().simple()
        ));
        let bytes = serde_json::to_vec(journal)
            .map_err(|error| format!("serialize AppContainer ACL journal: {error}"))?;
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)
            .map_err(|error| {
                format!(
                    "create AppContainer ACL journal temporary file {}: {error}",
                    temporary.display()
                )
            })?;
        if let Err(error) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
            drop(file);
            let _ = fs::remove_file(&temporary);
            return Err(format!(
                "durably write AppContainer ACL journal {}: {error}",
                temporary.display()
            ));
        }
        drop(file);
        let _change = self.lock_changes().map_err(|error| {
            let _ = fs::remove_file(&temporary);
            error
        })?;
        move_file_replace_write_through(&temporary, &destination).map_err(|error| {
            let _ = fs::remove_file(&temporary);
            format!(
                "commit AppContainer ACL journal {}: {error}",
                destination.display()
            )
        })?;
        Ok(destination)
    }

    fn remove(&self, profile_name: &str) -> Result<(), String> {
        let _change = self.lock_changes()?;
        let path = self.path_for(profile_name);
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!(
                "remove completed AppContainer ACL journal {}: {error}",
                path.display()
            )),
        }
    }

    fn remove_lock(&self, profile_name: &str) -> Result<(), String> {
        let path = self.lock_path_for(profile_name);
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!(
                "remove completed AppContainer ACL journal lock {}: {error}",
                path.display()
            )),
        }
    }
}

pub(super) struct AppContainerAclTransaction {
    store: AclJournalStore,
    journal: AclGrantJournal,
    lock_file: Option<File>,
    profile: Option<rappct::AppContainerProfile>,
    target_handles: Vec<Arc<File>>,
    baseline_bindings: Option<crate::sandbox::adapter::AttachedBaselineBindings>,
    acl_revoked: bool,
    profile_deleted: bool,
    /// A logon-SID grant was kept because another journal is unreadable; this journal stays on
    /// disk as its record for a later recovery.
    journal_retained: bool,
    journal_removed: bool,
    completed: bool,
}

impl AppContainerAclTransaction {
    pub(super) fn begin(
        profile_name: String,
        targets: Vec<AclGrantTarget>,
        lock_wait: AclLockWait,
    ) -> Result<Self, String> {
        Self::begin_at(default_acl_journal_root()?, profile_name, targets, lock_wait)
    }

    /// Recover what an interrupted run left in `journal_root`, then open a new journal there.
    pub(super) fn begin_at(
        journal_root: PathBuf,
        profile_name: String,
        targets: Vec<AclGrantTarget>,
        lock_wait: AclLockWait,
    ) -> Result<Self, String> {
        recover_pending_acl_transactions(journal_root.clone(), lock_wait.clone())?;
        Self::begin_in_store(journal_root, profile_name, targets, lock_wait)
    }

    /// The wait of every later change. A clean-up sets it before each attempt.
    pub(super) fn set_lock_wait(&mut self, lock_wait: AclLockWait) {
        self.store.lock_wait = lock_wait;
    }

    /// Leave the journal and the grants behind as an ended Handshake process does.
    #[cfg(test)]
    pub(super) fn abandon_as_after_crash(mut self) {
        self.target_handles.clear();
        drop(self.lock_file.take());
        std::mem::forget(self);
    }

    fn begin_in_store(
        journal_root: PathBuf,
        profile_name: String,
        targets: Vec<AclGrantTarget>,
        lock_wait: AclLockWait,
    ) -> Result<Self, String> {
        validate_profile_name(&profile_name)?;
        if let Some(target) = targets.iter().find(|target| !target.path.is_absolute()) {
            return Err(format!(
                "AppContainer ACL journal target must be absolute: {}",
                target.path.display()
            ));
        }
        let store = AclJournalStore::new(journal_root, lock_wait);
        let lock_file = store.acquire_lock(&profile_name).map_err(|error| {
            format!("acquire AppContainer ACL transaction lock for {profile_name}: {error}")
        })?;
        let journal = AclGrantJournal {
            schema_version: ACL_JOURNAL_SCHEMA_VERSION,
            profile_name,
            package_sid_sddl: None,
            logon_sid_sddl: None,
            phase: AclJournalPhase::Prepared,
            targets,
        };
        if let Err(error) = store.persist(&journal) {
            drop(lock_file);
            let _ = store.remove_lock(&journal.profile_name);
            return Err(error);
        }
        Ok(Self {
            store,
            journal,
            lock_file: Some(lock_file),
            profile: None,
            target_handles: Vec::new(),
            baseline_bindings: None,
            acl_revoked: false,
            profile_deleted: false,
            journal_retained: false,
            journal_removed: false,
            completed: false,
        })
    }

    pub(super) fn bind_baseline(
        &mut self, bindings: Option<crate::sandbox::adapter::AttachedBaselineBindings>,
    ) -> Result<(), String> {
        if let Some(bindings) = bindings.as_ref() {
            for target in &self.journal.targets {
                validate_baseline_path(bindings, &target.path)?;
            }
        }
        self.baseline_bindings = bindings;
        Ok(())
    }

    pub(super) fn create_profile(
        &mut self,
        display: &str,
        description: Option<&str>,
    ) -> Result<(), String> {
        let profile =
            ensure_appcontainer_profile(&self.journal.profile_name, display, description)?;
        self.journal.package_sid_sddl = Some(profile.sid.as_string().to_string());
        self.journal.phase = AclJournalPhase::ProfileCreated;
        self.profile = Some(profile);
        self.store.persist(&self.journal)?;
        Ok(())
    }

    pub(super) fn profile(&self) -> Result<&rappct::AppContainerProfile, String> {
        self.profile
            .as_ref()
            .ok_or_else(|| "AppContainer ACL transaction has no created profile".to_string())
    }

    pub(super) fn grant_all(&mut self) -> Result<(), String> {
        self.grant_all_inner(None)
    }

    pub(super) fn grant_all_cancellable(
        &mut self,
        cancellation: &StartupCancellation,
    ) -> Result<(), String> {
        self.grant_all_inner(Some(cancellation))
    }

    fn grant_all_inner(
        &mut self,
        cancellation: Option<&StartupCancellation>,
    ) -> Result<(), String> {
        let profile = self.profile()?;
        let sid = profile.sid.clone();
        // Only a cancellable start shows the detail in its error, and only one of them runs at a
        // time. So that error never names the folder of another start.
        let shows_detail = cancellation.is_some();
        if shows_detail {
            clear_acl_grant_stage_detail();
        }
        for index in 0..self.journal.targets.len() {
            if cancellation
                .map(StartupCancellation::is_cancelled)
                .unwrap_or(false)
            {
                return Err(self.rollback_grant_failure(format!(
                    "attached startup cancelled before ACL grant {}",
                    self.journal.targets[index].path.display()
                )));
            }
            let target = &self.journal.targets[index];
            let locked = if let Some(bindings) = self.baseline_bindings.as_ref() {
                baseline_target(bindings, &target.path).and_then(|handle| {
                    identity_from_handle(handle.as_ref(), &target.path).map(|identity| (handle, identity))
                })
            } else {
                lock_target_identity(target).map(|(handle, identity)| (Arc::new(handle), identity))
            };
            let (handle, identity) = match locked {
                Ok(locked) => locked,
                Err(error) => return Err(self.rollback_grant_failure(error)),
            };
            self.journal.targets[index].identity = Some(identity);
            if let Err(error) = self.store.persist(&self.journal) {
                return Err(self.rollback_grant_failure(error));
            }
            self.target_handles.push(handle);
            if shows_detail {
                set_acl_grant_stage_detail(
                    "wait for the access-list lock",
                    &self.journal.targets[index].path,
                );
            }
            let granted = self.store.lock_changes().and_then(|_change| {
                grant_target_on_handle(
                    &self.journal.targets[index], self.target_handles[index].as_ref(), &sid,
                )
            });
            if let Err(error) = granted {
                return Err(self.rollback_grant_failure(error));
            }
            if let Err(error) = self.grant_logon_write(index) {
                return Err(self.rollback_grant_failure(error));
            }
            if cancellation
                .map(StartupCancellation::is_cancelled)
                .unwrap_or(false)
            {
                return Err(self.rollback_grant_failure(format!(
                    "attached startup cancelled after ACL grant {}",
                    self.journal.targets[index].path.display()
                )));
            }
        }
        self.journal.phase = AclJournalPhase::GrantsApplied;
        if let Err(error) = self.store.persist(&self.journal) {
            let cleanup_error = self.cleanup().err();
            return Err(match cleanup_error {
                Some(cleanup_error) => format!(
                    "{error}; rollback also failed and recovery journal was retained: {cleanup_error}"
                ),
                None => error,
            });
        }
        Ok(())
    }

    /// Item-5 Option B: the WRITE_RESTRICTED jail token checks writes against its restricting
    /// SIDs (user, logon, Everyone) too. On a ReadWrite bind directory only, grant the logon SID
    /// the bind's own access mask (no Everyone/Authenticated Users), journaled before the grant.
    /// All transactions on one directory share the ACE: each records its use and the last one
    /// revokes it at teardown or recovery. An ACE that no journal records was there before
    /// Handshake and is left untouched. An inherited ACE does not count as present, because it
    /// disappears when the user of the parent directory ends.
    fn grant_logon_write(&mut self, index: usize) -> Result<(), String> {
        let target = &self.journal.targets[index];
        if target.kind != AclGrantTargetKind::Directory || target.access_mask & FILE_WRITE_DATA_MASK == 0 {
            return Ok(());
        }
        let logon = match self.journal.logon_sid_sddl.clone() {
            Some(logon) => logon,
            None => match super::restricted_appcontainer::current_logon_sid_sddl()? {
                Some(logon) => logon,
                None => return Ok(()),
            },
        };
        let identity = target.identity.clone().ok_or_else(|| {
            format!("logon SID grant target {} has no recorded identity", target.path.display())
        })?;
        let handle = self.target_handles[index].clone();
        // The check, the record and the grant are one step for every other transaction.
        let _change = self.store.lock_changes()?;
        let present = acl_contains_explicit_sid_on_handle(handle.as_ref(), &target.path, &logon)?;
        if present {
            match self.store.logon_grant_use(&self.journal.profile_name, &identity, &logon)? {
                LogonGrantUse::Unused => return Ok(()),
                LogonGrantUse::UsedElsewhere => {}
                LogonGrantUse::Unknown(reason) => {
                    return Err(format!(
                        "cannot tell who placed the logon SID entry on {}: {reason}",
                        target.path.display()
                    ))
                }
            }
        }
        self.journal.logon_sid_sddl = Some(logon.clone());
        self.journal.targets[index].logon_grant = true;
        self.store.persist(&self.journal)?;
        if present {
            return Ok(());
        }
        grant_sid_on_handle(&self.journal.targets[index], handle.as_ref(), &logon)
    }

    fn rollback_grant_failure(&mut self, error: String) -> String {
        match self.cleanup() {
            Ok(()) => error,
            Err(cleanup_error) => format!(
                "{error}; rollback also failed and recovery journal was retained: {cleanup_error}"
            ),
        }
    }

    pub(super) fn cleanup(&mut self) -> Result<(), String> {
        if self.completed {
            return Ok(());
        }
        let sid_sddl = self
            .profile
            .as_ref()
            .map(|profile| profile.sid.as_string().to_string())
            .or_else(|| self.journal.package_sid_sddl.clone());
        if !self.acl_revoked {
            if let Some(sid_sddl) = sid_sddl.as_deref() {
                let _change = self.store.lock_changes()?;
                revoke_all_targets_on_handles(&self.journal.targets, &self.target_handles, sid_sddl)?;
            }
            if let Some(reason) =
                release_logon_grants(&self.store, &mut self.journal, &self.target_handles)?
            {
                eprintln!(
                    "windows_native_jail: logon SID entry kept, recovery journal {} retained: {reason}",
                    self.store.path_for(&self.journal.profile_name).display()
                );
                self.journal_retained = true;
            }
            self.acl_revoked = true;
            self.target_handles.clear();
        }
        if !self.profile_deleted {
            if self.profile.is_some() || self.journal.package_sid_sddl.is_some() {
                // Derive a deletion handle; retain the original profile/SID
                // in this transaction until the OS acknowledges deletion.
                let profile = derive_appcontainer_profile(&self.journal.profile_name)?;
                delete_appcontainer_profile(profile)?;
            }
            self.profile_deleted = true;
            self.profile.take();
        }
        if !self.journal_removed {
            if !self.journal_retained {
                self.store.remove(&self.journal.profile_name)?;
            }
            self.journal_removed = true;
        }
        drop(self.lock_file.take());
        self.store.remove_lock(&self.journal.profile_name)?;
        self.completed = true;
        Ok(())
    }
}

impl Drop for AppContainerAclTransaction {
    fn drop(&mut self) {
        self.set_lock_wait(AclLockWait::CLEANUP);
        if let Err(error) = self.cleanup() {
            eprintln!(
                "windows_native_jail: AppContainer ACL cleanup incomplete for {}; recovery journal retained: {error}",
                self.journal.profile_name
            );
        }
    }
}

pub(super) fn ensure_default_acl_recovery(lock_wait: AclLockWait) -> Result<(), String> {
    if DEFAULT_ACL_RECOVERY.get().is_none() {
        recover_pending_acl_transactions(default_acl_journal_root()?, lock_wait)?;
        let _ = DEFAULT_ACL_RECOVERY.set(());
    }
    Ok(())
}

pub(super) fn ensure_appcontainer_profile(
    name: &str,
    display: &str,
    description: Option<&str>,
) -> Result<rappct::AppContainerProfile, String> {
    let _guard = APP_CONTAINER_PROFILE_API_LOCK
        .lock()
        .map_err(|_| "AppContainer profile API lock poisoned".to_string())?;
    let _cross_process_guard = NamedMutexGuard::acquire()?;
    rappct::AppContainerProfile::ensure(name, display, description)
        .map_err(|error| error.to_string())
}

pub(super) fn delete_appcontainer_profile(
    profile: rappct::AppContainerProfile,
) -> Result<(), String> {
    let _guard = APP_CONTAINER_PROFILE_API_LOCK
        .lock()
        .map_err(|_| "AppContainer profile API lock poisoned".to_string())?;
    let _cross_process_guard = NamedMutexGuard::acquire()?;
    profile.delete().map_err(|error| error.to_string())
}

fn derive_appcontainer_profile(name: &str) -> Result<rappct::AppContainerProfile, String> {
    let _guard = APP_CONTAINER_PROFILE_API_LOCK
        .lock()
        .map_err(|_| "AppContainer profile API lock poisoned".to_string())?;
    let _cross_process_guard = NamedMutexGuard::acquire()?;
    let sid = rappct::derive_sid_from_name(name).map_err(|error| error.to_string())?;
    Ok(rappct::AppContainerProfile {
        name: name.to_string(),
        sid,
    })
}

fn default_acl_journal_root() -> Result<PathBuf, String> {
    let local_app_data = std::env::var_os("LOCALAPPDATA").ok_or_else(|| {
        "LOCALAPPDATA is unavailable; refusing non-durable AppContainer ACL grants".to_string()
    })?;
    Ok(PathBuf::from(local_app_data)
        .join("Handshake")
        .join("runtime")
        .join("windows-native-jail")
        .join(ACL_JOURNAL_DIR))
}

fn recover_pending_acl_transactions(root: PathBuf, lock_wait: AclLockWait) -> Result<(), String> {
    DEFAULT_ACL_RECOVERY_STAGE.store(1, Ordering::Release);
    let store = AclJournalStore::new(root.clone(), lock_wait);
    if !root.exists() {
        return Ok(());
    }
    let mut journals = Vec::new();
    for entry in fs::read_dir(&root)
        .map_err(|error| format!("read AppContainer ACL journal directory: {error}"))?
    {
        let path = entry
            .map_err(|error| format!("read AppContainer ACL journal entry: {error}"))?
            .path();
        if path.extension().and_then(|value| value.to_str()) == Some("json") {
            journals.push(path);
        }
    }
    journals.sort();
    for path in journals {
        let profile_name = path
            .file_stem()
            .and_then(|value| value.to_str())
            .ok_or_else(|| {
                format!(
                    "invalid AppContainer ACL journal filename {}",
                    path.display()
                )
            })?;
        validate_profile_name(profile_name)?;
        DEFAULT_ACL_RECOVERY_STAGE.store(2, Ordering::Release);
        let lock_file = match store.acquire_lock(profile_name) {
            Ok(lock_file) => lock_file,
            Err(error) if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) => {
                continue;
            }
            Err(error) => {
                return Err(format!(
                    "acquire AppContainer ACL recovery lock for {profile_name}: {error}"
                ));
            }
        };
        DEFAULT_ACL_RECOVERY_STAGE.store(3, Ordering::Release);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                drop(lock_file);
                store.remove_lock(profile_name)?;
                continue;
            }
            Err(error) => {
                return Err(format!(
                    "read AppContainer ACL journal {}: {error}",
                    path.display()
                ));
            }
        };
        let mut journal: AclGrantJournal = serde_json::from_slice(&bytes).map_err(|error| {
            format!(
                "parse AppContainer ACL journal {} fail-closed: {error}",
                path.display()
            )
        })?;
        if journal.schema_version != ACL_JOURNAL_SCHEMA_VERSION {
            return Err(format!(
                "unsupported AppContainer ACL journal schema {} in {}",
                journal.schema_version,
                path.display()
            ));
        }
        validate_profile_name(&journal.profile_name)?;
        if path.file_stem().and_then(|value| value.to_str()) != Some(&journal.profile_name) {
            return Err(format!(
                "AppContainer ACL journal filename/profile mismatch in {}",
                path.display()
            ));
        }
        if let Some(target) = journal
            .targets
            .iter()
            .find(|target| !target.path.is_absolute())
        {
            return Err(format!(
                "AppContainer ACL journal contains non-absolute target {}",
                target.path.display()
            ));
        }
        // Recovery must never create new OS state. SID derivation is
        // deterministic from the validated profile name and lets us verify
        // and revoke any persisted grants before deleting the old profile.
        // Windows documents that deleting a non-existent AppContainer profile
        // succeeds, which also covers a crash before profile creation.
        DEFAULT_ACL_RECOVERY_STAGE.store(4, Ordering::Release);
        let profile = derive_appcontainer_profile(&journal.profile_name)?;
        if let Some(expected_sid) = journal.package_sid_sddl.as_deref() {
            if !profile.sid.as_string().eq_ignore_ascii_case(expected_sid) {
                return Err(format!(
                    "AppContainer ACL journal SID mismatch for {}",
                    journal.profile_name
                ));
            }
        }
        DEFAULT_ACL_RECOVERY_STAGE.store(5, Ordering::Release);
        let kept = store
            .lock_changes()
            .and_then(|_change| revoke_all_targets(&journal.targets, profile.sid.as_string()))
            .and_then(|()| release_logon_grants(&store, &mut journal, &[]))
            .map_err(|error| {
                format!("recover AppContainer ACL journal {}: {error}", path.display())
            })?;
        DEFAULT_ACL_RECOVERY_STAGE.store(6, Ordering::Release);
        delete_appcontainer_profile(profile)?;
        DEFAULT_ACL_RECOVERY_STAGE.store(7, Ordering::Release);
        match kept {
            Some(reason) => eprintln!(
                "windows_native_jail: logon SID entry kept, recovery journal {} retained: {reason}",
                path.display()
            ),
            None => store.remove(&journal.profile_name)?,
        }
        drop(lock_file);
        store.remove_lock(&journal.profile_name)?;
    }
    Ok(())
}

fn validate_profile_name(profile_name: &str) -> Result<(), String> {
    if profile_name.starts_with(DETACHED_PROFILE_PREFIX)
        || profile_name.starts_with(ATTACHED_PROFILE_PREFIX)
        || profile_name.starts_with("handshake.acl.test.")
    {
        Ok(())
    } else {
        Err(format!(
            "refusing AppContainer ACL journal for unrecognized profile name {profile_name}"
        ))
    }
}

fn baseline_path(path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute() || path.components().any(|part|
        matches!(part, std::path::Component::ParentDir | std::path::Component::CurDir))
    {
        return Err("baseline path must be absolute without dot components".into());
    }
    Ok(super::adapter::windows_named_security_path(path.to_path_buf()))
}

/// READ_CONTROL | WRITE_DAC | FILE_READ_ATTRIBUTES | FILE_READ_DATA
const ACL_CHANGE_ACCESS: u32 = 0x0002_0000 | 0x0004_0000 | 0x80 | 1;

fn open_object(path: &Path, access: u32, flags: u32) -> std::io::Result<File> {
    OpenOptions::new().access_mode(access)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(flags)
        .open(path)
}

fn checked_handle(path: &Path, acl_write: bool) -> Result<File, String> {
    let access = if acl_write { ACL_CHANGE_ACCESS } else { 0x0002_0000 | 0x80 };
    let file = open_object(path, access, FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .map_err(|error| format!("open no-reparse object {}: {error}", path.display()))?;
    require_no_reparse(&file, path)?;
    Ok(file)
}

fn require_no_reparse(file: &File, path: &Path) -> Result<(), String> {
    let info = reparse_info(file, path)?;
    if info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 || info.ReparseTag != 0 {
        return Err(format!("reparse object forbidden at baseline boundary: {}", path.display()));
    }
    Ok(())
}

/// Refuse to change the access list of a link. Files with another tag, for example of a cloud
/// folder or of compression, are the object itself.
fn require_no_link(file: &File, path: &Path) -> Result<(), String> {
    const NAME_SURROGATE_TAG: u32 = 0x2000_0000;
    let info = reparse_info(file, path)?;
    if info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        && info.ReparseTag & NAME_SURROGATE_TAG != 0
    {
        return Err(format!("refusing an ACL change on the link {}", path.display()));
    }
    Ok(())
}

fn reparse_info(file: &File, path: &Path) -> Result<FILE_ATTRIBUTE_TAG_INFO, String> {
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    if unsafe { GetFileInformationByHandleEx(
        file.as_raw_handle() as _, FileAttributeTagInfo,
        (&mut info as *mut FILE_ATTRIBUTE_TAG_INFO).cast(),
        std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
    ) } == 0 {
        return Err(format!("query reparse attributes {}: {}", path.display(), std::io::Error::last_os_error()));
    }
    Ok(info)
}

fn baseline_identity(file: &File, path: &Path)
    -> Result<crate::sandbox::adapter::AttachedObjectIdentity, String>
{
    let identity = identity_from_handle(file, path)?;
    Ok(crate::sandbox::adapter::AttachedObjectIdentity {
        volume_serial_number: identity.volume_serial_number, file_id: identity.file_id,
    })
}

pub(super) fn capture_baseline_bindings(paths: &[PathBuf])
    -> Result<crate::sandbox::adapter::AttachedBaselineBindings, String>
{
    use crate::sandbox::adapter::{AttachedAncestorLease, AttachedBaselineBindings, AttachedObjectLease};
    if paths.is_empty() { return Err("baseline path set is empty".into()); }
    let mut objects = std::collections::BTreeMap::new();
    for original in paths {
        let path = baseline_path(original)?;
        if objects.contains_key(&path) { continue; }
        let mut ancestors = Vec::new();
        for ancestor in path.ancestors().skip(1).collect::<Vec<_>>().into_iter().rev() {
            let file = Arc::new(checked_handle(ancestor, false)?);
            let identity = baseline_identity(file.as_ref(), ancestor)?;
            ancestors.push(AttachedAncestorLease { path: ancestor.to_path_buf(), identity, file });
        }
        let file = Arc::new(checked_handle(&path, true)?);
        let identity = baseline_identity(file.as_ref(), &path)?;
        let content_file = if file.metadata().map_err(|error| error.to_string())?.is_file() {
            let content = OpenOptions::new().access_mode(1 | 0x80)
                .share_mode(FILE_SHARE_READ)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&path).map_err(|error| format!(
                    "open baseline content read lease {}: {error}", path.display()))?;
            require_no_reparse(&content, &path)?;
            if baseline_identity(&content, &path)? != identity {
                return Err(format!("content lease identity changed: {}", path.display()));
            }
            Some(Arc::new(content))
        } else { None };
        objects.insert(path, AttachedObjectLease { identity, file, content_file, ancestors });
    }
    let bindings = AttachedBaselineBindings { objects: Arc::new(objects) };
    for path in bindings.objects.keys() { validate_baseline_path(&bindings, path)?; }
    Ok(bindings)
}

pub(super) fn validate_baseline_path(
    bindings: &crate::sandbox::adapter::AttachedBaselineBindings, path: &Path,
) -> Result<(), String> {
    let path = baseline_path(path)?;
    let lease = bindings.objects.get(&path).ok_or_else(||
        format!("path absent from captured adapter baseline: {}", path.display()))?;
    for ancestor in &lease.ancestors {
        require_no_reparse(ancestor.file.as_ref(), &ancestor.path)?;
        if baseline_identity(ancestor.file.as_ref(), &ancestor.path)? != ancestor.identity {
            return Err("retained ancestor handle identity drift".into());
        }
        let current = checked_handle(&ancestor.path, false)?;
        if baseline_identity(&current, &ancestor.path)? != ancestor.identity {
            return Err(format!("ancestor identity changed: {}", ancestor.path.display()));
        }
    }
    require_no_reparse(lease.file.as_ref(), &path)?;
    if baseline_identity(lease.file.as_ref(), &path)? != lease.identity {
        return Err("retained target handle identity drift".into());
    }
    if let Some(content) = &lease.content_file {
        require_no_reparse(content.as_ref(), &path)?;
        if baseline_identity(content.as_ref(), &path)? != lease.identity {
            return Err("retained content handle identity drift".into());
        }
    }
    let current = checked_handle(&path, false)?;
    if baseline_identity(&current, &path)? != lease.identity {
        return Err(format!("target identity differs from captured baseline: {}", path.display()));
    }
    Ok(())
}

fn baseline_target(
    bindings: &crate::sandbox::adapter::AttachedBaselineBindings, path: &Path,
) -> Result<Arc<File>, String> {
    validate_baseline_path(bindings, path)?;
    let path = baseline_path(path)?;
    Ok(bindings.objects.get(&path).ok_or("baseline target disappeared")?.file.clone())
}

pub(super) fn baseline_file(
    bindings: &crate::sandbox::adapter::AttachedBaselineBindings, path: &Path,
) -> Result<File, String> {
    validate_baseline_path(bindings, path)?;
    let path = baseline_path(path)?;
    let lease = bindings.objects.get(&path).ok_or("baseline target disappeared")?;
    lease.content_file.as_ref().ok_or("baseline content read requires a regular file")?
        .try_clone().map_err(|error| error.to_string())
}

fn grant_target_to_package(
    target: &AclGrantTarget, sid: &rappct::sid::AppContainerSid,
) -> Result<(), String> {
    let (handle, _) = lock_target_identity(target)?;
    grant_target_on_handle(target, &handle, sid)
}

fn grant_target_on_handle(
    target: &AclGrantTarget, handle: &File, sid: &rappct::sid::AppContainerSid,
) -> Result<(), String> {
    grant_sid_on_handle(target, handle, sid.as_string())
}

/// End this journal's use of the logon-SID grants it records (item-5 Option B). The ACE is
/// revoked only when no other journal records its use. An unreadable journal counts as a use:
/// the ACE and this journal's record of it stay, and the reason is returned.
fn release_logon_grants(
    store: &AclJournalStore,
    journal: &mut AclGrantJournal,
    handles: &[Arc<File>],
) -> Result<Option<String>, String> {
    let Some(logon) = journal.logon_sid_sddl.clone() else { return Ok(None) };
    if !journal.targets.iter().any(|target| target.logon_grant) {
        return Ok(None);
    }
    // The check, the revoke and the record are one step for every other transaction.
    let _change = store.lock_changes()?;
    let mut released = journal.clone();
    let mut changed = false;
    let mut kept = None;
    let mut errors = Vec::new();
    for (index, target) in journal.targets.iter().enumerate().rev() {
        if !target.logon_grant { continue; }
        let Some(identity) = target.identity.as_ref() else { continue };
        let result = match store.logon_grant_use(&journal.profile_name, identity, &logon)? {
            LogonGrantUse::UsedElsewhere => Ok(()),
            LogonGrantUse::Unknown(reason) => {
                kept = Some(reason);
                continue;
            }
            LogonGrantUse::Unused => match handles.get(index) {
                Some(handle) => revoke_package_sid_on_handle(target, handle.as_ref(), &logon),
                None => revoke_package_sid(target, &logon),
            },
        };
        match result {
            Ok(()) => {
                released.targets[index].logon_grant = false;
                changed = true;
            }
            Err(error) => errors.push(error),
        }
    }
    if changed {
        store.persist(&released)?;
        *journal = released;
    }
    if errors.is_empty() {
        Ok(kept)
    } else {
        Err(format!("logon SID revoke failed: {}", errors.join(" | ")))
    }
}

fn grant_sid_on_handle(
    target: &AclGrantTarget, handle: &File, sid_sddl: &str,
) -> Result<(), String> {
    let _guard = APP_CONTAINER_ACL_API_LOCK.lock()
        .map_err(|_| "AppContainer ACL API lock poisoned".to_string())?;
    require_no_link(handle, &target.path)?;
    require_non_null_dacl_on_handle(handle, &target.path)?;
    let sid_w = to_wide(std::ffi::OsStr::new(sid_sddl));
    let mut raw_sid: PSID = null_mut();
    if unsafe { ConvertStringSidToSidW(sid_w.as_ptr(), &mut raw_sid) } == 0 {
        return Err("convert grant package SID failed".into());
    }
    let _sid_guard = LocalAllocGuard::new(raw_sid);
    let mut old_dacl: *mut ACL = null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    let status = unsafe { GetSecurityInfo(handle.as_raw_handle() as _, SE_FILE_OBJECT,
        DACL_SECURITY_INFORMATION, null_mut(), null_mut(), &mut old_dacl, null_mut(), &mut descriptor) };
    if status != ERROR_SUCCESS { return Err(format!("GetSecurityInfo grant: {status}")); }
    let _descriptor = LocalAllocGuard::new(descriptor);
    let mut trustee = TRUSTEE_W::default();
    trustee.TrusteeForm = TRUSTEE_IS_SID;
    trustee.TrusteeType = TRUSTEE_IS_UNKNOWN;
    trustee.ptstrName = raw_sid.cast::<u16>() as PWSTR;
    let entry = EXPLICIT_ACCESS_W {
        grfAccessPermissions: target.access_mask, grfAccessMode: GRANT_ACCESS,
        // Same inheritance as rappct's existing file/directory grant.
        grfInheritance: if target.kind == AclGrantTargetKind::Directory { 3 } else { 0 },
        Trustee: trustee,
    };
    let mut new_dacl: *mut ACL = null_mut();
    let status = unsafe { SetEntriesInAclW(1, &entry, old_dacl, &mut new_dacl) };
    if status != ERROR_SUCCESS { return Err(format!("SetEntriesInAclW grant: {status}")); }
    let _new_dacl = LocalAllocGuard::new(new_dacl);
    let status = unsafe { SetSecurityInfo(handle.as_raw_handle() as _, SE_FILE_OBJECT,
        DACL_SECURITY_INFORMATION, null_mut(), null_mut(), new_dacl, null_mut()) };
    if status != ERROR_SUCCESS { return Err(format!("SetSecurityInfo grant: {status}")); }
    Ok(())
}

fn require_non_null_dacl_on_handle(handle: &File, path: &Path) -> Result<(), String> {
    let mut dacl: *mut ACL = null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    let status = unsafe {
        GetSecurityInfo(
            handle.as_raw_handle() as _,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut descriptor,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!(
            "GetNamedSecurityInfoW failed for {} before AppContainer ACL grant: Win32 error {status}",
            path.display()
        ));
    }
    let _descriptor_guard = LocalAllocGuard::new(descriptor);
    if dacl.is_null() {
        return Err(format!(
            "refusing AppContainer ACL grant on {} because it has a null DACL whose semantics cannot be preserved by SID-specific revoke",
            path.display()
        ));
    }
    Ok(())
}

/// Lock the object of a grant. The path was resolved when the targets were collected and stands in
/// the journal. The handle must still have that path, so a folder on the way that became a link in
/// the meantime cannot lead the grant to another object. The handle has no delete sharing: the
/// target cannot be renamed or replaced while it is open, and every change goes through it.
fn lock_target_identity(target: &AclGrantTarget) -> Result<(File, AclObjectIdentity), String> {
    let (handle, identity) = open_target(target)?;
    let resolved = path_of_handle(&handle, &target.path)?;
    if !same_path(&resolved, &long_path(&target.path)) {
        return Err(format!(
            "refusing AppContainer ACL grant on {} because the path now leads to {}",
            target.path.display(),
            resolved.display()
        ));
    }
    Ok((handle, identity))
}

/// Open a target as its path leads now. A withdrawal compares the identity with the journal, so it
/// reaches the object of the grant or none.
fn open_target(target: &AclGrantTarget) -> Result<(File, AclObjectIdentity), String> {
    let path = baseline_path(&target.path)?;
    let handle = open_object(&path, ACL_CHANGE_ACCESS, FILE_FLAG_BACKUP_SEMANTICS).map_err(|error| {
        format!("open AppContainer ACL target {}: {error}", path.display())
    })?;
    let identity = identity_from_handle(&handle, &target.path)?;
    Ok((handle, identity))
}

/// The path of an open object with every link resolved, as `std::fs::canonicalize` gives it.
fn path_of_handle(handle: &File, path: &Path) -> Result<PathBuf, String> {
    let resolved = wide_text(|buffer, length| unsafe {
        GetFinalPathNameByHandleW(handle.as_raw_handle() as _, buffer, length, 0)
    })
    .map_err(|error| format!("resolve AppContainer ACL target {}: {error}", path.display()))?;
    Ok(super::adapter::windows_named_security_path(resolved))
}

/// The path with its short 8.3 names written out. This follows no link.
fn long_path(path: &Path) -> PathBuf {
    let short = to_wide(path.as_os_str());
    wide_text(|buffer, length| unsafe { GetLongPathNameW(short.as_ptr(), buffer, length) })
        .map_or_else(|_| path.to_path_buf(), super::adapter::windows_named_security_path)
}

fn same_path(left: &Path, right: &Path) -> bool {
    left.to_string_lossy().to_lowercase() == right.to_string_lossy().to_lowercase()
}

/// Calls a Windows function that returns the needed length when its buffer is too small.
fn wide_text(read: impl Fn(PWSTR, u32) -> u32) -> std::io::Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    let mut buffer = vec![0u16; 512];
    loop {
        let length = read(buffer.as_mut_ptr(), buffer.len() as u32) as usize;
        if length == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if length < buffer.len() {
            return Ok(std::ffi::OsString::from_wide(&buffer[..length]).into());
        }
        buffer.resize(length + 1, 0);
    }
}

fn identity_from_handle(handle: &File, path: &Path) -> Result<AclObjectIdentity, String> {
    let mut info = FILE_ID_INFO::default();
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw_handle() as _,
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(format!(
            "GetFileInformationByHandleEx(FileIdInfo) failed for AppContainer ACL target {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(AclObjectIdentity {
        volume_serial_number: info.VolumeSerialNumber,
        file_id: info.FileId.Identifier,
    })
}

fn revoke_package_sid(target: &AclGrantTarget, sid_sddl: &str) -> Result<(), String> {
    let (handle, _) = open_target(target)?;
    revoke_package_sid_on_handle(target, &handle, sid_sddl)
}

fn revoke_package_sid_on_handle(target: &AclGrantTarget, handle: &File, sid_sddl: &str) -> Result<(), String> {
    let expected_identity = target.identity.as_ref().ok_or_else(|| {
        format!(
            "refusing AppContainer SID revoke for {} because its durable file identity is absent",
            target.path.display()
        )
    })?;
    require_no_link(handle, &target.path)?;
    let actual_identity = identity_from_handle(handle, &target.path)?;
    if &actual_identity != expected_identity {
        return Err(format!(
            "refusing AppContainer SID revoke for {} because the current path identity does not match the journaled grant target",
            target.path.display()
        ));
    }
    // The journal persists target identity before the ACL write. A crash or
    // deadline can therefore leave an ambiguous record where no ACE was ever
    // applied. Inspecting first avoids an unnecessary DACL rewrite (and its
    // directory inheritance propagation) while still revoking every SID that
    // is actually present.
    if !acl_contains_sid_on_handle(handle, &target.path, sid_sddl)? {
        return Ok(());
    }
    let _guard = APP_CONTAINER_ACL_API_LOCK
        .lock()
        .map_err(|_| "AppContainer ACL API lock poisoned".to_string())?;
    let sid_w = to_wide(std::ffi::OsStr::new(sid_sddl));
    let mut sid: PSID = null_mut();
    if unsafe { ConvertStringSidToSidW(sid_w.as_ptr(), &mut sid) } == 0 {
        return Err(format!(
            "ConvertStringSidToSidW failed for AppContainer SID {sid_sddl}: {}",
            std::io::Error::last_os_error()
        ));
    }
    let _sid_guard = LocalAllocGuard::new(sid);

    let mut old_dacl: *mut ACL = null_mut();
    let mut security_descriptor: PSECURITY_DESCRIPTOR = null_mut();
    let status = unsafe {
        GetSecurityInfo(
            handle.as_raw_handle() as _,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut old_dacl,
            null_mut(),
            &mut security_descriptor,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!(
            "GetNamedSecurityInfoW failed for {} while revoking AppContainer SID: Win32 error {status}",
            target.path.display()
        ));
    }
    let _descriptor_guard = LocalAllocGuard::new(security_descriptor);

    let mut trustee = TRUSTEE_W::default();
    trustee.TrusteeForm = TRUSTEE_IS_SID;
    trustee.TrusteeType = TRUSTEE_IS_UNKNOWN;
    trustee.ptstrName = sid.cast::<u16>() as PWSTR;
    let entry = EXPLICIT_ACCESS_W {
        grfAccessPermissions: 0,
        grfAccessMode: REVOKE_ACCESS,
        grfInheritance: 0,
        Trustee: trustee,
    };
    let mut new_dacl: *mut ACL = null_mut();
    let status = unsafe { SetEntriesInAclW(1, &entry, old_dacl, &mut new_dacl) };
    if status != ERROR_SUCCESS {
        return Err(format!(
            "SetEntriesInAclW failed for {} while revoking AppContainer SID: Win32 error {status}",
            target.path.display()
        ));
    }
    let _new_dacl_guard = LocalAllocGuard::new(new_dacl);
    let status = unsafe {
        SetSecurityInfo(
            handle.as_raw_handle() as _,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            new_dacl,
            null(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!(
            "SetNamedSecurityInfoW failed for {} while revoking AppContainer SID: Win32 error {status}",
            target.path.display()
        ));
    }
    Ok(())
}

fn acl_contains_sid(path: &Path, sid_sddl: &str) -> Result<bool, String> {
    let handle = checked_handle(path, false)?;
    acl_contains_sid_on_handle(&handle, path, sid_sddl)
}

fn acl_contains_sid_on_handle(handle: &File, path: &Path, sid_sddl: &str) -> Result<bool, String> {
    acl_contains_sid_where(handle, path, sid_sddl, |_| true)
}

/// Like `acl_contains_sid_on_handle`, without entries inherited from a parent folder.
fn acl_contains_explicit_sid_on_handle(
    handle: &File, path: &Path, sid_sddl: &str,
) -> Result<bool, String> {
    acl_contains_sid_where(handle, path, sid_sddl, |flags| flags & INHERITED_ACE_FLAG == 0)
}

fn acl_contains_sid_where(
    handle: &File, path: &Path, sid_sddl: &str, accepts_flags: impl Fn(u8) -> bool,
) -> Result<bool, String> {
    use windows_sys::Win32::Security::{
        AclSizeInformation, EqualSid, GetAce, GetAclInformation, ACCESS_ALLOWED_ACE, ACE_HEADER,
        ACL_SIZE_INFORMATION,
    };

    const ACCESS_ALLOWED_ACE_TYPE_VALUE: u8 = 0;

    let sid_w = to_wide(std::ffi::OsStr::new(sid_sddl));
    let mut sid: PSID = null_mut();
    if unsafe { ConvertStringSidToSidW(sid_w.as_ptr(), &mut sid) } == 0 {
        return Err(format!(
            "ConvertStringSidToSidW failed while inspecting AppContainer SID {sid_sddl}: {}",
            std::io::Error::last_os_error()
        ));
    }
    let _sid_guard = LocalAllocGuard::new(sid);
    let mut dacl: *mut ACL = null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    let status = unsafe {
        GetSecurityInfo(
            handle.as_raw_handle() as _,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut descriptor,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!(
            "GetNamedSecurityInfoW failed for {} while inspecting AppContainer SID: Win32 error {status}",
            path.display()
        ));
    }
    let _descriptor_guard = LocalAllocGuard::new(descriptor);
    if dacl.is_null() {
        return Ok(false);
    }
    let mut info = ACL_SIZE_INFORMATION::default();
    if unsafe {
        GetAclInformation(
            dacl,
            (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
            std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    } == 0
    {
        return Err(format!(
            "GetAclInformation failed for {} while inspecting AppContainer SID: {}",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    for index in 0..info.AceCount {
        let mut ace: *mut c_void = null_mut();
        if unsafe { GetAce(dacl, index, &mut ace) } == 0 {
            return Err(format!(
                "GetAce failed for {} while inspecting AppContainer SID: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        let header = unsafe { &*(ace.cast::<ACE_HEADER>()) };
        if header.AceType != ACCESS_ALLOWED_ACE_TYPE_VALUE || !accepts_flags(header.AceFlags) {
            continue;
        }
        let allowed = ace.cast::<ACCESS_ALLOWED_ACE>();
        let ace_sid = unsafe { (&mut (*allowed).SidStart as *mut u32).cast::<c_void>() };
        if unsafe { EqualSid(ace_sid, sid) } != 0 {
            return Ok(true);
        }
    }
    Ok(false)
}

fn revoke_all_targets_on_handles(
    targets: &[AclGrantTarget], handles: &[Arc<File>], sid_sddl: &str,
) -> Result<(), String> {
    let mut errors = Vec::new();
    for (index, target) in targets.iter().enumerate().rev() {
        if target.identity.is_none() { continue; }
        let result = match handles.get(index) {
            Some(handle) => revoke_package_sid_on_handle(target, handle.as_ref(), sid_sddl),
            None => revoke_package_sid(target, sid_sddl), // genuine restart/journal recovery
        };
        if let Err(error) = result { errors.push(error); }
    }
    if errors.is_empty() { Ok(()) } else { Err(errors.join(" | ")) }
}

fn revoke_all_targets(targets: &[AclGrantTarget], sid_sddl: &str) -> Result<(), String> {
    let errors = targets
        .iter()
        .rev()
        .filter(|target| target.identity.is_some())
        .filter_map(|target| revoke_package_sid(target, sid_sddl).err())
        .collect::<Vec<_>>();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "AppContainer SID revoke failed for {} target(s): {}",
            errors.len(),
            errors.join(" | ")
        ))
    }
}

fn move_file_replace_write_through(source: &Path, destination: &Path) -> Result<(), String> {
    let source_w = to_wide(source.as_os_str());
    let destination_w = to_wide(destination.as_os_str());
    let ok = unsafe {
        MoveFileExW(
            source_w.as_ptr(),
            destination_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error().to_string())
    } else {
        Ok(())
    }
}

fn to_wide(value: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    value.encode_wide().chain(std::iter::once(0)).collect()
}

struct LocalAllocGuard(*mut c_void);

impl LocalAllocGuard {
    fn new<T>(pointer: *mut T) -> Self {
        Self(pointer.cast())
    }
}

impl Drop for LocalAllocGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                LocalFree(self.0 as HLOCAL);
            }
        }
    }
}

/// Runs `action` while another thread holds the lock for access-list changes of `journal_root`.
#[cfg(test)]
pub(super) fn while_acl_changes_are_locked(journal_root: &Path, action: impl FnOnce()) {
    let (locked, is_locked) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let root = journal_root.to_path_buf();
    let holder = std::thread::spawn(move || {
        let guard = NamedMutexGuard::acquire_acl_change(&root, &AclLockWait::CLEANUP);
        locked.send(guard.is_ok()).expect("report the lock");
        let _ = released.recv();
        drop(guard);
    });
    assert!(is_locked.recv().expect("lock holder"), "the lock is held");
    action();
    drop(release);
    holder.join().expect("lock holder ends");
}

/// Runs a Windows tool without a window.
#[cfg(test)]
pub(super) fn run_tool(tool: &str, args: &[&std::ffi::OsStr]) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let system = PathBuf::from(std::env::var_os("SystemRoot").expect("Windows root")).join("System32");
    let output = std::process::Command::new(system.join(tool))
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .expect("run Windows tool");
    assert!(output.status.success(), "{tool}: {output:?}");
}

#[cfg(test)]
pub(super) fn make_junction(link: &Path, folder: &Path) {
    run_tool("cmd.exe", &[
        "/D".as_ref(),
        "/C".as_ref(),
        "mklink".as_ref(),
        "/J".as_ref(),
        link.as_os_str(),
        folder.as_os_str(),
    ]);
}

/// The entries of an access list in their order, as SDDL text. Test comparison only.
#[cfg(test)]
pub(super) fn access_entries(path: &Path) -> Vec<String> {
    use windows_sys::Win32::Security::Authorization::ConvertSecurityDescriptorToStringSecurityDescriptorW;
    let handle = checked_handle(path, false).expect("open object to read its access list");
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    let status = unsafe {
        GetSecurityInfo(
            handle.as_raw_handle() as _,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        )
    };
    assert_eq!(status, ERROR_SUCCESS, "read access list of {}", path.display());
    let _descriptor = LocalAllocGuard::new(descriptor);
    let mut text: PWSTR = null_mut();
    let ok = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            DACL_SECURITY_INFORMATION,
            &mut text,
            null_mut(),
        )
    };
    assert_ne!(ok, 0, "convert access list of {}", path.display());
    let _text = LocalAllocGuard::new(text);
    let mut length = 0usize;
    while unsafe { *text.add(length) } != 0 {
        length += 1;
    }
    let sddl = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, length) });
    sddl.split('(')
        .skip(1)
        .map(|entry| entry.split(')').next().unwrap_or_default().to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const READ_WRITE_MASK: u32 = rappct::acl::AccessMask::FILE_GENERIC_READ.0
        | rappct::acl::AccessMask::FILE_GENERIC_WRITE.0;

    fn logon_sid() -> String {
        super::super::restricted_appcontainer::current_logon_sid_sddl()
            .expect("read logon SID")
            .expect("the test session has a logon SID")
    }

    /// A folder and a journal folder of one test. The mutex name follows the journal folder, so
    /// no test waits for a running Handshake.
    struct SharedFolder {
        journals: tempfile::TempDir,
        _files: tempfile::TempDir,
        folder: PathBuf,
        before: Vec<String>,
        logon: String,
    }

    impl SharedFolder {
        fn new() -> Self {
            let files = tempfile::tempdir().expect("create ACL target root");
            let folder = files.path().join("shared");
            fs::create_dir(&folder).expect("create shared folder");
            Self {
                journals: tempfile::tempdir().expect("create journal root"),
                before: access_entries(&folder),
                _files: files,
                folder,
                logon: logon_sid(),
            }
        }

        /// A transaction with a profile and no grants; no recovery runs first.
        fn prepared(&self, folder: &Path, label: &str) -> AppContainerAclTransaction {
            let mut transaction = AppContainerAclTransaction::begin_in_store(
                self.journals.path().to_path_buf(),
                test_profile_name(label),
                vec![AclGrantTarget::directory(folder.to_path_buf(), READ_WRITE_MASK)],
                AclLockWait::CLEANUP,
            )
            .expect("prepare folder transaction");
            transaction
                .create_profile("Handshake ACL shared folder test", None)
                .expect("create folder profile");
            transaction
        }

        fn granted(&self, label: &str) -> AppContainerAclTransaction {
            let mut transaction = self.prepared(&self.folder, label);
            transaction.grant_all().expect("grant folder");
            transaction
        }

        fn recover(&self) -> Result<(), String> {
            recover_pending_acl_transactions(self.journals.path().to_path_buf(), AclLockWait::CLEANUP)
        }

        fn has(&self, sid: &str) -> bool {
            acl_contains_sid(&self.folder, sid).expect("inspect shared folder")
        }

        fn change_by_hand(&self, change: impl FnOnce(&AclGrantTarget, &File) -> Result<(), String>) {
            let mut target = AclGrantTarget::directory(self.folder.clone(), READ_WRITE_MASK);
            let (handle, identity) = lock_target_identity(&target).expect("open shared folder");
            target.identity = Some(identity);
            change(&target, &handle).expect("change shared folder");
        }

        fn journal_count(&self) -> usize {
            fs::read_dir(self.journals.path())
                .expect("read journal root")
                .filter(|entry| {
                    entry.as_ref().expect("journal entry").path().extension()
                        == Some(std::ffi::OsStr::new("json"))
                })
                .count()
        }

        fn assert_clean(&self) {
            assert_eq!(access_entries(&self.folder), self.before);
            assert_eq!(self.journal_count(), 0);
        }
    }

    fn package_sid(transaction: &AppContainerAclTransaction) -> String {
        transaction.profile().expect("profile").sid.as_string().to_string()
    }

    /// Make every write of this journal fail; `unblock_journal` puts the last one back.
    fn block_journal(transaction: &AppContainerAclTransaction) -> (PathBuf, PathBuf) {
        let path = transaction.store.path_for(&transaction.journal.profile_name);
        let aside = path.with_extension("aside");
        fs::rename(&path, &aside).expect("set journal aside");
        fs::create_dir(&path).expect("block journal path");
        (path, aside)
    }

    fn unblock_journal((path, aside): (PathBuf, PathBuf)) {
        fs::remove_dir(&path).expect("remove journal blocker");
        fs::rename(&aside, &path).expect("put journal back");
    }

    #[test]
    fn last_user_of_a_shared_folder_revokes_the_logon_entry_in_both_orders() {
        for first_ends_first in [true, false] {
            let shared = SharedFolder::new();
            let first = shared.granted("shared-first");
            let second = shared.granted("shared-other");
            let (mut ending, mut staying) =
                if first_ends_first { (first, second) } else { (second, first) };

            let ending_sid = package_sid(&ending);
            ending.cleanup().expect("end one user");
            assert!(!shared.has(&ending_sid));
            assert!(shared.has(&package_sid(&staying)));
            assert!(
                shared.has(&shared.logon),
                "the running user keeps the shared entry (first_ends_first={first_ends_first})"
            );

            staying.cleanup().expect("end last user");
            shared.assert_clean();
        }
    }

    #[test]
    fn recovery_of_a_crashed_user_keeps_the_logon_entry_for_the_running_one() {
        let shared = SharedFolder::new();
        let first = shared.granted("crash-first");
        let first_sid = package_sid(&first);
        let mut second = shared.granted("crash-second");
        first.abandon_as_after_crash();

        shared.recover().expect("recover the crashed user");
        assert!(!shared.has(&first_sid));
        assert!(shared.has(&shared.logon));

        second.cleanup().expect("end last user");
        shared.assert_clean();
    }

    #[test]
    fn recovery_revokes_the_logon_entry_when_the_running_user_ended_first() {
        let shared = SharedFolder::new();
        let first = shared.granted("late-first");
        let mut second = shared.granted("late-second");
        first.abandon_as_after_crash();
        second.cleanup().expect("end the running user before any recovery");
        assert!(shared.has(&shared.logon), "the crashed user still records the entry");

        shared.recover().expect("recover the crashed user");
        shared.assert_clean();
    }

    #[test]
    fn logon_entry_from_before_handshake_stays() {
        let shared = SharedFolder::new();
        shared.change_by_hand(|target, handle| grant_sid_on_handle(target, handle, &shared.logon));
        let before = access_entries(&shared.folder);

        let mut first = shared.granted("prior-first");
        let mut second = shared.granted("prior-second");
        first.cleanup().expect("end first user");
        second.cleanup().expect("end second user");
        assert!(shared.has(&shared.logon));
        assert_eq!(access_entries(&shared.folder), before);
        assert_eq!(shared.journal_count(), 0);
    }

    #[test]
    fn user_of_a_subfolder_keeps_the_logon_entry_when_the_parent_user_ends() {
        let shared = SharedFolder::new();
        let child = shared.folder.join("child");
        fs::create_dir(&child).expect("create subfolder");
        let child_before = access_entries(&child);

        let mut outer = shared.granted("nested-outer");
        let mut inner = shared.prepared(&child, "nested-inner");
        inner.grant_all().expect("grant subfolder");
        outer.cleanup().expect("end user of the parent folder");
        assert_eq!(access_entries(&shared.folder), shared.before);
        assert!(acl_contains_sid(&child, &shared.logon).expect("inspect subfolder"));

        inner.cleanup().expect("end user of the subfolder");
        assert_eq!(access_entries(&child), child_before);
        shared.assert_clean();
    }

    #[test]
    fn journal_of_an_earlier_sign_in_neither_keeps_nor_removes_todays_entry() {
        const EARLIER_LOGON: &str = "S-1-5-5-4021-7";
        let shared = SharedFolder::new();
        let mut earlier = shared.granted("earlier");
        shared.change_by_hand(|target, handle| {
            revoke_package_sid_on_handle(target, handle, &shared.logon)?;
            grant_sid_on_handle(target, handle, EARLIER_LOGON)
        });
        earlier.journal.logon_sid_sddl = Some(EARLIER_LOGON.to_string());
        earlier.store.persist(&earlier.journal).expect("write earlier journal");
        earlier.abandon_as_after_crash();

        let mut ended = shared.granted("today-ended");
        ended.cleanup().expect("end today's user");
        assert!(!shared.has(&shared.logon), "an earlier sign-in is no user of today's entry");
        assert!(shared.has(EARLIER_LOGON));

        let mut today = shared.granted("today");
        shared.recover().expect("recover the earlier sign-in");
        assert!(shared.has(&shared.logon), "recovery removes only its own logon SID");
        assert!(!shared.has(EARLIER_LOGON));
        today.cleanup().expect("end today's last user");
        shared.assert_clean();
    }

    #[test]
    fn unreadable_journal_keeps_the_logon_entry_and_its_record() {
        let shared = SharedFolder::new();
        let mut user = shared.granted("beside-bad");
        let sid = package_sid(&user);
        let unreadable = shared.journals.path().join("handshake.acl.test.unreadable.json");
        fs::write(&unreadable, b"not a journal").expect("write unreadable journal");

        // The readable journal of the running user tells who placed the entry.
        let mut second = shared.granted("second-bad");
        let record = fs::read(second.store.path_for(&second.journal.profile_name))
            .expect("read journal of the second user");
        let record: AclGrantJournal = serde_json::from_slice(&record).expect("parse journal");
        assert!(record.targets[0].logon_grant, "the second use is recorded");
        second.cleanup().expect("end second user");
        assert!(shared.has(&shared.logon), "the first user keeps the shared entry");
        assert_eq!(shared.journal_count(), 2, "only the second user's record is gone");

        user.cleanup().expect("the end of the user does not wait for a repair");
        assert!(!shared.has(&sid));
        assert!(shared.has(&shared.logon), "never removed on a guess");
        assert_eq!(shared.journal_count(), 2, "the kept entry stays recorded");
        let error = shared.recover().expect_err("the recovery reports the unreadable journal");
        assert!(error.contains("handshake.acl.test.unreadable.json"), "{error}");
        assert!(shared.has(&shared.logon));

        fs::remove_file(&unreadable).expect("remove unreadable journal");
        shared.recover().expect("recover the kept entry");
        shared.assert_clean();
    }

    #[test]
    fn grant_is_refused_when_only_an_unreadable_journal_can_explain_the_logon_entry() {
        let shared = SharedFolder::new();
        let crashed = shared.granted("bad-owner");
        let path = crashed.store.path_for(&crashed.journal.profile_name);
        let name = path.file_name().expect("journal name").to_string_lossy().to_string();
        crashed.abandon_as_after_crash();
        let record = fs::read(&path).expect("read journal");
        fs::write(&path, b"not a journal").expect("damage journal");

        let mut refused = shared.prepared(&shared.folder, "refused");
        let sid = package_sid(&refused);
        let error = refused.grant_all().expect_err("nobody can tell who placed the entry");
        assert!(error.contains("cannot tell who placed the logon SID entry"), "{error}");
        assert!(error.contains(&name), "{error}");
        assert!(!error.contains("rollback also failed"), "{error}");
        assert!(!shared.has(&sid), "the refused grant is rolled back");
        assert!(shared.has(&shared.logon), "never removed on a guess");
        assert_eq!(shared.journal_count(), 1, "only the unreadable journal is left");

        fs::write(&path, record).expect("repair journal");
        shared.recover().expect("recover the crashed user");
        shared.assert_clean();
    }

    #[test]
    fn logon_entry_is_not_placed_without_its_record() {
        let shared = SharedFolder::new();
        let mut transaction = shared.prepared(&shared.folder, "record-first");
        // Read-only first: the package grant is made and no logon entry is needed yet.
        transaction.journal.targets[0].access_mask = rappct::acl::AccessMask::FILE_GENERIC_READ.0;
        transaction.grant_all().expect("grant read access");
        transaction.journal.targets[0].access_mask = READ_WRITE_MASK;
        let blocked = block_journal(&transaction);
        transaction.grant_logon_write(0).expect_err("the record cannot be written");
        assert!(!shared.has(&shared.logon), "the record comes before the grant");
        unblock_journal(blocked);
        transaction.cleanup().expect("end transaction");
        shared.assert_clean();
    }

    #[test]
    fn recovery_after_a_crash_between_record_and_grant() {
        for second_user in [false, true] {
            let shared = SharedFolder::new();
            let first = shared.granted("recorded");
            // The state on disk after the record and before the grant.
            shared.change_by_hand(|target, handle| {
                revoke_package_sid_on_handle(target, handle, &shared.logon)
            });
            first.abandon_as_after_crash();
            let second = second_user.then(|| shared.granted("after-record"));

            shared.recover().expect("recover a record without a grant");
            assert_eq!(shared.has(&shared.logon), second_user);
            if let Some(mut second) = second {
                second.cleanup().expect("end second user");
            }
            shared.assert_clean();
        }
    }

    #[test]
    fn recovery_after_a_crash_between_withdrawal_and_journal_write() {
        for second_user in [false, true] {
            let shared = SharedFolder::new();
            let mut first = shared.granted("withdrawn");
            let blocked = block_journal(&first);
            first.cleanup().expect_err("the withdrawal cannot be recorded");
            assert!(!shared.has(&shared.logon), "the withdrawal itself was made");
            unblock_journal(blocked);
            assert!(first.journal.targets[0].logon_grant, "an unrecorded withdrawal is not done");
            first.abandon_as_after_crash();
            let second = second_user.then(|| shared.granted("after-withdr"));

            shared.recover().expect("recover a withdrawal without a record");
            assert_eq!(shared.has(&shared.logon), second_user);
            if let Some(mut second) = second {
                second.cleanup().expect("end second user");
            }
            shared.assert_clean();
        }
    }

    #[test]
    fn change_mutex_wait_is_limited_and_an_abandoned_mutex_is_acquired() {
        let limit = |milliseconds| AclLockWait::Limit(Duration::from_millis(milliseconds));
        let journals = tempfile::tempdir().expect("create journal root");
        let root = journals.path().to_path_buf();
        let (held, wait_held) = std::sync::mpsc::channel();
        let (end, wait_end) = std::sync::mpsc::channel::<()>();
        let owner = std::thread::spawn(move || {
            let guard = NamedMutexGuard::acquire_acl_change(&root, &limit(5_000)).expect("own the mutex");
            held.send(()).expect("report ownership");
            let _ = wait_end.recv();
            std::mem::forget(guard); // the thread ends without a release
        });
        wait_held.recv().expect("mutex is owned");
        let error = NamedMutexGuard::acquire_acl_change(journals.path(), &limit(50))
            .err()
            .expect("the wait has a limit");
        assert!(error.contains("mutex exceeded 50 ms"), "{error}");
        let other = tempfile::tempdir().expect("create other journal root");
        NamedMutexGuard::acquire_acl_change(other.path(), &limit(50))
            .expect("another journal folder never waits");

        // A start waits until its own limit or its cancellation, not for a fixed time.
        let started = Instant::now();
        let start = Arc::new(StartupCancellation::with_deadline(started + Duration::from_millis(200)));
        let error = NamedMutexGuard::acquire_acl_change(journals.path(), &AclLockWait::Startup(start))
            .err()
            .expect("the start limit ends the wait");
        assert!(error.contains("the start ended after"), "{error}");
        assert!(started.elapsed() >= Duration::from_millis(200), "{:?}", started.elapsed());
        let cancelled = Arc::new(StartupCancellation::default());
        cancelled.cancel_before_resume();
        NamedMutexGuard::acquire_acl_change(journals.path(), &AclLockWait::Startup(cancelled))
            .err()
            .expect("a cancelled start does not wait");

        end.send(()).expect("end the owner");
        owner.join().expect("owner thread");
        NamedMutexGuard::acquire_acl_change(journals.path(), &limit(5_000))
            .expect("an abandoned mutex is acquired");
    }

    #[test]
    fn parent_without_read_control_does_not_refuse_the_target() {
        let shared = SharedFolder::new();
        let parent = shared.folder.parent().expect("parent folder").to_path_buf();
        run_tool("icacls.exe", &[shared.folder.as_os_str(), "/inheritance:d".as_ref()]);
        // Enough to use and delete the folder, but no READ_CONTROL, also not for its owner.
        run_tool("icacls.exe", &[
            parent.as_os_str(),
            "/inheritance:r".as_ref(),
            "/grant:r".as_ref(),
            "*S-1-3-4:(RA,RD,X,S,WD,AD,DC,DE)".as_ref(),
        ]);
        checked_handle(&parent, false).expect_err("the parent refuses READ_CONTROL");

        let before = access_entries(&shared.folder);
        let mut transaction = shared.prepared(&shared.folder, "no-read-ctrl");
        transaction.grant_all().expect("only the target needs READ_CONTROL");
        assert_ne!(access_entries(&shared.folder), before);
        transaction.cleanup().expect("withdraw");
        assert_eq!(access_entries(&shared.folder), before);
    }

    #[test]
    fn grant_refuses_a_path_that_became_a_link_and_withdrawal_reaches_only_its_object() {
        let shared = SharedFolder::new();
        let parent = shared.folder.parent().expect("parent folder").to_path_buf();
        let other = parent.join("other");
        fs::create_dir(&other).expect("create other folder");
        fs::create_dir(other.join("inner")).expect("create other inner folder");
        let other_before = access_entries(&other);

        // The resolved path is a link now, and then a folder below that link.
        let swapped = parent.join("swapped");
        make_junction(&swapped, &other);
        for path in [swapped.clone(), swapped.join("inner")] {
            let error = lock_target_identity(&AclGrantTarget::directory(path, READ_WRITE_MASK))
                .err()
                .expect("a link can lead a grant to another folder");
            assert!(error.contains("now leads to"), "{error}");
        }

        // The folder was moved after the grant and a link stands in its place.
        let transaction = shared.granted("moved");
        let sid = transaction.profile().expect("profile").sid.as_string().to_string();
        transaction.abandon_as_after_crash();
        let moved = parent.join("moved");
        fs::rename(&shared.folder, &moved).expect("move the folder");
        make_junction(&shared.folder, &other);
        shared.recover().expect_err("the link leads to another folder");
        assert_eq!(access_entries(&other), other_before, "the other folder is untouched");
        assert!(acl_contains_sid(&moved, &sid).expect("read moved folder"));
        fs::remove_dir(&shared.folder).expect("remove the link");
        make_junction(&shared.folder, &moved);
        shared.recover().expect("the link leads to the object of the grant");
        assert!(!acl_contains_sid(&moved, &sid).expect("read moved folder"));
        assert!(!access_entries(&moved).iter().any(|entry| entry.ends_with(&shared.logon)));
    }

    /// A volume can only be mounted in a folder with administrator rights, so this test needs a
    /// prepared one. It works in a temporary folder on that volume.
    #[test]
    #[ignore = "needs HANDSHAKE_TEST_MOUNTED_VOLUME: a folder with a mounted NTFS volume that has no drive letter"]
    fn folder_on_a_volume_without_a_drive_letter_is_granted_and_withdrawn() {
        let mounted = PathBuf::from(
            std::env::var_os("HANDSHAKE_TEST_MOUNTED_VOLUME").expect("folder with a mounted volume"),
        );
        let link = open_object(&mounted, 0x80, FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .expect("open mount folder");
        require_no_link(&link, &mounted).expect_err("a volume is mounted in this folder");
        let files = tempfile::tempdir_in(&mounted).expect("create folder on the volume");
        let folder = super::super::adapter::windows_named_security_path(
            fs::canonicalize(files.path()).expect("resolve folder on the volume"),
        );
        assert!(same_path(&folder, &long_path(files.path())), "the volume has no drive letter");

        let shared = SharedFolder::new();
        let before = access_entries(&folder);
        let mut transaction = shared.prepared(&folder, "mounted-vol");
        transaction.grant_all().expect("grant a folder on a mounted volume");
        assert_ne!(access_entries(&folder), before);
        transaction.cleanup().expect("withdraw");
        assert_eq!(access_entries(&folder), before);
    }

    fn test_profile_name(label: &str) -> String {
        format!(
            "handshake.acl.test.{label}.{}",
            uuid::Uuid::now_v7().simple()
        )
    }

    #[test]
    fn sid_specific_revoke_preserves_unrelated_appcontainer_ace() {
        let temp = tempfile::tempdir().expect("create ACL test directory");
        let target = temp.path().join("shared.txt");
        fs::write(&target, b"acl-test").expect("write ACL target");
        let first = ensure_appcontainer_profile(
            &test_profile_name("first"),
            "Handshake ACL test first",
            None,
        )
        .expect("create first profile");
        let second = ensure_appcontainer_profile(
            &test_profile_name("second"),
            "Handshake ACL test second",
            None,
        )
        .expect("create second profile");
        let grant =
            AclGrantTarget::file(target.clone(), rappct::acl::AccessMask::FILE_GENERIC_READ.0);
        grant_target_to_package(&grant, &first.sid).expect("grant first SID");
        grant_target_to_package(&grant, &second.sid).expect("grant second SID");

        let (_identity_lock, identity) = lock_target_identity(&grant).expect("lock grant identity");
        let mut grant = grant;
        grant.identity = Some(identity);
        revoke_package_sid(&grant, first.sid.as_string()).expect("revoke first SID");
        assert!(!acl_contains_sid(&target, first.sid.as_string()).expect("inspect first SID"));
        assert!(acl_contains_sid(&target, second.sid.as_string()).expect("inspect second SID"));

        revoke_package_sid(&grant, second.sid.as_string()).expect("revoke second SID");
        delete_appcontainer_profile(first).expect("delete first profile");
        delete_appcontainer_profile(second).expect("delete second profile");
    }

    #[test]
    fn pending_journal_recovery_revokes_acl_and_removes_journal() {
        let journal_root = tempfile::tempdir().expect("create journal root");
        let target_root = tempfile::tempdir().expect("create ACL target root");
        let target = target_root.path().join("recovery.txt");
        fs::write(&target, b"recovery-test").expect("write recovery target");
        let profile_name = test_profile_name("recovery");
        let mut transaction = AppContainerAclTransaction::begin_in_store(
            journal_root.path().to_path_buf(),
            profile_name.clone(),
            vec![AclGrantTarget::file(
                target.clone(),
                rappct::acl::AccessMask::FILE_GENERIC_READ.0,
            )],
            AclLockWait::CLEANUP,
        )
        .expect("prepare transaction");
        transaction
            .create_profile("Handshake ACL recovery test", None)
            .expect("create recovery profile");
        let sid = transaction
            .profile()
            .expect("profile")
            .sid
            .as_string()
            .to_string();
        transaction.grant_all().expect("apply recovery grant");
        assert!(acl_contains_sid(&target, &sid).expect("inspect granted SID"));
        drop(transaction.lock_file.take());
        std::mem::forget(transaction);

        recover_pending_acl_transactions(journal_root.path().to_path_buf(), AclLockWait::CLEANUP)
            .expect("recover pending transaction");
        assert!(!acl_contains_sid(&target, &sid).expect("inspect recovered SID"));
        assert!(!journal_root
            .path()
            .join(format!("{profile_name}.json"))
            .exists());
    }

    #[test]
    fn live_transaction_handle_blocks_target_rename() {
        let journal_root = tempfile::tempdir().expect("create journal root");
        let target_root = tempfile::tempdir().expect("create ACL target root");
        let target = target_root.path().join("live-rename.txt");
        let renamed = target_root.path().join("renamed.txt");
        fs::write(&target, b"live-rename-test").expect("write ACL target");
        let profile_name = test_profile_name("live-rename");
        let mut transaction = AppContainerAclTransaction::begin_in_store(
            journal_root.path().to_path_buf(),
            profile_name,
            vec![AclGrantTarget::file(
                target.clone(),
                rappct::acl::AccessMask::FILE_GENERIC_READ.0,
            )],
            AclLockWait::CLEANUP,
        )
        .expect("prepare transaction");
        transaction
            .create_profile("Handshake ACL live rename test", None)
            .expect("create profile");
        transaction.grant_all().expect("apply grant");

        fs::rename(&target, &renamed)
            .expect_err("identity lock must prevent rename while the grant is live");
        transaction.cleanup().expect("cleanup transaction");
    }

    #[test]
    fn recovery_rejects_missing_renamed_target_and_retains_journal() {
        let journal_root = tempfile::tempdir().expect("create journal root");
        let target_root = tempfile::tempdir().expect("create ACL target root");
        let target = target_root.path().join("original.txt");
        let renamed = target_root.path().join("renamed.txt");
        fs::write(&target, b"rename-recovery-test").expect("write ACL target");
        let profile_name = test_profile_name("rename");
        let mut transaction = AppContainerAclTransaction::begin_in_store(
            journal_root.path().to_path_buf(),
            profile_name.clone(),
            vec![AclGrantTarget::file(
                target.clone(),
                rappct::acl::AccessMask::FILE_GENERIC_READ.0,
            )],
            AclLockWait::CLEANUP,
        )
        .expect("prepare transaction");
        transaction
            .create_profile("Handshake ACL rename recovery test", None)
            .expect("create profile");
        let sid = transaction
            .profile()
            .expect("profile")
            .sid
            .as_string()
            .to_string();
        transaction.grant_all().expect("apply grant");
        transaction.target_handles.clear();
        drop(transaction.lock_file.take());
        std::mem::forget(transaction);
        fs::rename(&target, &renamed).expect("simulate post-crash target rename");

        let error = recover_pending_acl_transactions(journal_root.path().to_path_buf(), AclLockWait::CLEANUP)
            .expect_err("recovery must fail closed when the journaled path is missing");
        assert!(error.contains("open AppContainer ACL target"), "{error}");
        assert!(error.contains(&format!("{profile_name}.json")), "the journal is named: {error}");
        assert!(
            error.contains(target.file_name().and_then(|name| name.to_str()).expect("target name")),
            "{error}"
        );
        assert!(journal_root
            .path()
            .join(format!("{profile_name}.json"))
            .exists());
        assert!(acl_contains_sid(&renamed, &sid).expect("renamed object retains SID"));

        fs::rename(&renamed, &target).expect("restore original path for recovery");
        recover_pending_acl_transactions(journal_root.path().to_path_buf(), AclLockWait::CLEANUP)
            .expect("recover after restoring original identity");
        assert!(!acl_contains_sid(&target, &sid).expect("SID revoked after identity restore"));
        assert!(!journal_root
            .path()
            .join(format!("{profile_name}.json"))
            .exists());
    }

    #[test]
    fn recovery_rejects_replacement_target_and_retains_journal() {
        let journal_root = tempfile::tempdir().expect("create journal root");
        let target_root = tempfile::tempdir().expect("create ACL target root");
        let target = target_root.path().join("original.txt");
        let granted_object = target_root.path().join("granted-object.txt");
        fs::write(&target, b"replacement-recovery-test").expect("write ACL target");
        let profile_name = test_profile_name("replace");
        let mut transaction = AppContainerAclTransaction::begin_in_store(
            journal_root.path().to_path_buf(),
            profile_name.clone(),
            vec![AclGrantTarget::file(
                target.clone(),
                rappct::acl::AccessMask::FILE_GENERIC_READ.0,
            )],
            AclLockWait::CLEANUP,
        )
        .expect("prepare transaction");
        transaction
            .create_profile("Handshake ACL replacement recovery test", None)
            .expect("create profile");
        let sid = transaction
            .profile()
            .expect("profile")
            .sid
            .as_string()
            .to_string();
        transaction.grant_all().expect("apply grant");
        transaction.target_handles.clear();
        drop(transaction.lock_file.take());
        std::mem::forget(transaction);
        fs::rename(&target, &granted_object).expect("move granted object after simulated crash");
        fs::write(&target, b"replacement").expect("place replacement at journaled path");

        let error = recover_pending_acl_transactions(journal_root.path().to_path_buf(), AclLockWait::CLEANUP)
            .expect_err("recovery must reject a replacement object");
        assert!(error.contains("identity does not match"), "{error}");
        assert!(journal_root
            .path()
            .join(format!("{profile_name}.json"))
            .exists());
        assert!(acl_contains_sid(&granted_object, &sid).expect("granted object retains SID"));

        fs::remove_file(&target).expect("remove replacement");
        fs::rename(&granted_object, &target).expect("restore granted object identity");
        recover_pending_acl_transactions(journal_root.path().to_path_buf(), AclLockWait::CLEANUP)
            .expect("recover after restoring granted object");
        assert!(!acl_contains_sid(&target, &sid).expect("SID revoked after identity restore"));
        assert!(!journal_root
            .path()
            .join(format!("{profile_name}.json"))
            .exists());
    }

    #[test]
    fn recovery_skips_journal_owned_by_live_transaction() {
        let journal_root = tempfile::tempdir().expect("create journal root");
        let target_root = tempfile::tempdir().expect("create ACL target root");
        let target = target_root.path().join("active.txt");
        fs::write(&target, b"active-test").expect("write active target");
        let profile_name = test_profile_name("active");
        let mut transaction = AppContainerAclTransaction::begin_in_store(
            journal_root.path().to_path_buf(),
            profile_name.clone(),
            vec![AclGrantTarget::file(
                target.clone(),
                rappct::acl::AccessMask::FILE_GENERIC_READ.0,
            )],
            AclLockWait::CLEANUP,
        )
        .expect("prepare active transaction");
        transaction
            .create_profile("Handshake ACL active test", None)
            .expect("create active profile");
        let sid = transaction
            .profile()
            .expect("profile")
            .sid
            .as_string()
            .to_string();
        transaction.grant_all().expect("apply active grant");

        recover_pending_acl_transactions(journal_root.path().to_path_buf(), AclLockWait::CLEANUP)
            .expect("active transaction must be skipped");
        assert!(acl_contains_sid(&target, &sid).expect("inspect active SID"));
        assert!(journal_root
            .path()
            .join(format!("{profile_name}.json"))
            .exists());

        transaction.cleanup().expect("cleanup active transaction");
        assert!(!acl_contains_sid(&target, &sid).expect("inspect cleaned SID"));
    }

    #[test]
    fn partial_grant_failure_rolls_back_prior_grant() {
        let journal_root = tempfile::tempdir().expect("create journal root");
        let target_root = tempfile::tempdir().expect("create ACL target root");
        let valid_target = target_root.path().join("valid.txt");
        fs::write(&valid_target, b"rollback-test").expect("write rollback target");
        let missing_target = target_root.path().join("missing.txt");
        let profile_name = test_profile_name("rollback");
        let mut transaction = AppContainerAclTransaction::begin_in_store(
            journal_root.path().to_path_buf(),
            profile_name.clone(),
            vec![
                AclGrantTarget::file(
                    valid_target.clone(),
                    rappct::acl::AccessMask::FILE_GENERIC_READ.0,
                ),
                AclGrantTarget::file(missing_target, rappct::acl::AccessMask::FILE_GENERIC_READ.0),
            ],
            AclLockWait::CLEANUP,
        )
        .expect("prepare transaction");
        transaction
            .create_profile("Handshake ACL rollback test", None)
            .expect("create rollback profile");
        let sid = transaction
            .profile()
            .expect("profile")
            .sid
            .as_string()
            .to_string();
        transaction
            .grant_all()
            .expect_err("missing second target must fail grant transaction");
        assert!(!acl_contains_sid(&valid_target, &sid).expect("inspect rolled back SID"));
        assert!(!journal_root
            .path()
            .join(format!("{profile_name}.json"))
            .exists());
    }
}
