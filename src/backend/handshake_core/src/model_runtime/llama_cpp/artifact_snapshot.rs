//! Exact-byte capture boundary for llama.cpp's path-only GGUF loader.
//!
//! The bytes that are checked are the bytes that are loaded. On Windows the
//! configured file itself is held open against writers, deletion and renaming
//! until the native load has read it, and the loader receives the path of that
//! held file. A file that cannot be held so (a network share, or one that
//! another program writes to) is copied through one handle into a private
//! deny-write stage in the app's data folder. Linux/Android copy into a sealed
//! memfd. Every digest, GGUF, split-model, and tokenizer check is performed on
//! the held bytes. Other Unix targets fail closed until an equivalent sealed
//! fresh-offset descriptor path is proven.

use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};

#[cfg(any(target_os = "linux", target_os = "android"))]
use std::io::{Seek, SeekFrom};

use sha2::{Digest, Sha256};
#[cfg(windows)]
use tempfile::Builder;
use tempfile::TempDir;

#[cfg(windows)]
use crate::model_runtime::model_folder;
use crate::model_runtime::{
    LlamaCppArtifactIntegrityReceipt, ModelArtifactComponentIntegrity, ModelRuntimeError,
    RuntimeArtifactIntegrityReceipt, RuntimeKind,
};

use super::{gguf_loader, tokenizer_cache::LlamaTokenizer};

#[derive(Debug)]
pub(super) struct CapturedGgufArtifact {
    stage: RetainedGgufStage,
    receipt: RuntimeArtifactIntegrityReceipt,
    tokenizer: LlamaTokenizer,
}

#[derive(Debug)]
struct RetainedGgufStage {
    // On Linux/Android this owns a sealed memfd. On Windows it is opened with
    // read-only sharing, so other handles cannot write, replace, or delete the
    // stage. Other Unix targets fail before constructing this value. The guard
    // is dropped before optional TempDir cleanup.
    immutability_guard: Option<File>,
    _directory: Option<TempDir>,
    original_path: Option<PathBuf>,
    load_path: PathBuf,
}

impl CapturedGgufArtifact {
    pub(super) fn staged_path(&self) -> &Path {
        &self.stage.load_path
    }

    pub(super) fn receipt(&self) -> &RuntimeArtifactIntegrityReceipt {
        &self.receipt
    }

    pub(super) fn tokenizer(&self) -> &LlamaTokenizer {
        &self.tokenizer
    }

}

impl Drop for RetainedGgufStage {
    fn drop(&mut self) {
        // Closing the deny-write guard first lets Windows cleanup clear the
        // read-only attribute and remove the private stage.
        drop(self.immutability_guard.take());
        #[cfg(windows)]
        if let Some(original_path) = self.original_path.as_ref() {
            if let Ok(metadata) = fs::metadata(original_path) {
                let mut permissions = metadata.permissions();
                permissions.set_readonly(false);
                let _ = fs::set_permissions(original_path, permissions);
            }
        }
    }
}

pub(super) fn capture_gguf_artifact(
    source_path: &Path,
    expected_sha256: [u8; 32],
) -> Result<CapturedGgufArtifact, ModelRuntimeError> {
    // A path-level preflight prevents a FIFO/device open from blocking. The
    // post-open metadata check below remains authoritative against replacement
    // between this check and the single source open.
    let path_metadata = fs::metadata(source_path).map_err(|error| {
        ModelRuntimeError::LoadError(format!(
            "failed to inspect llama.cpp artifact {}: {error}",
            source_path.display()
        ))
    })?;
    if !path_metadata.is_file() {
        return Err(non_regular_source(source_path));
    }

    #[cfg(windows)]
    if let Some(stage) = lock_in_place(source_path) {
        return verify_held_bytes(stage, expected_sha256);
    }

    let mut source = open_source_once(source_path).map_err(|error| {
        ModelRuntimeError::LoadError(format!(
            "failed to open llama.cpp artifact {}: {error}",
            source_path.display()
        ))
    })?;
    let source_metadata = source.metadata().map_err(|error| {
        ModelRuntimeError::LoadError(format!(
            "failed to inspect opened llama.cpp artifact {}: {error}",
            source_path.display()
        ))
    })?;
    if !source_metadata.is_file() {
        return Err(non_regular_source(source_path));
    }
    let source_length = source_metadata.len();
    if source_length == 0 {
        return Err(ModelRuntimeError::LoadError(format!(
            "llama.cpp artifact is empty: {}",
            source_path.display()
        )));
    }

    let (mut staged, stage) = create_writable_stage(source_length)?;

    // Bound the copy to the opened file's initial length. Short reads prove
    // truncation; one trailing read proves the source did not grow underneath
    // the capture. No path reopen is used.
    let copied = {
        let mut bounded = (&mut source).take(source_length);
        std::io::copy(&mut bounded, &mut staged).map_err(|error| {
            ModelRuntimeError::LoadError(format!(
                "failed to stage llama.cpp artifact {}: {error}",
                source_path.display()
            ))
        })?
    };
    if copied != source_length {
        return Err(ModelRuntimeError::LoadError(format!(
            "llama.cpp artifact changed length during capture: expected {source_length} bytes, copied {copied}"
        )));
    }
    let mut trailing = [0_u8; 1];
    if source.read(&mut trailing).map_err(|error| {
        ModelRuntimeError::LoadError(format!(
            "failed to verify llama.cpp artifact length after capture: {error}"
        ))
    })? != 0
    {
        return Err(ModelRuntimeError::LoadError(
            "llama.cpp artifact grew during capture".to_string(),
        ));
    }
    staged.flush().map_err(|error| {
        ModelRuntimeError::LoadError(format!(
            "failed to flush staged llama.cpp artifact: {error}"
        ))
    })?;
    staged.sync_all().map_err(|error| {
        ModelRuntimeError::LoadError(format!("failed to sync staged llama.cpp artifact: {error}"))
    })?;
    let stage = finalize_writable_stage(stage, staged)?;
    verify_held_bytes(stage, expected_sha256)
}

fn verify_held_bytes(
    stage: RetainedGgufStage,
    expected_sha256: [u8; 32],
) -> Result<CapturedGgufArtifact, ModelRuntimeError> {
    // Bind the held bytes to the configured digest before parsing any
    // attacker-controlled metadata beyond the fixed header.
    let held = stage.immutability_guard.as_ref().ok_or_else(|| {
        ModelRuntimeError::LoadError("llama.cpp artifact is not held against writers".to_string())
    })?;
    let gguf = hash_and_measure(held)?;
    let receipt = RuntimeArtifactIntegrityReceipt::from(
        LlamaCppArtifactIntegrityReceipt::from_gguf_component(gguf)?,
    );
    receipt.validate_for_runtime_expected(RuntimeKind::LlamaCpp, expected_sha256)?;
    gguf_loader::validate_gguf_magic(&stage.load_path)?;
    let tokenizer = gguf_loader::parse_gguf_tokenizer_metadata(&stage.load_path)?;

    Ok(CapturedGgufArtifact {
        stage,
        receipt,
        tokenizer,
    })
}

fn hash_and_measure(mut file: impl Read) -> Result<ModelArtifactComponentIntegrity, ModelRuntimeError> {
    let mut hasher = Sha256::new();
    let mut length_bytes = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| {
            ModelRuntimeError::LoadError(format!(
                "failed to read staged llama.cpp artifact: {error}"
            ))
        })?;
        if read == 0 {
            break;
        }
        length_bytes = length_bytes
            .checked_add(read as u64)
            .ok_or_else(|| ModelRuntimeError::LoadError("GGUF length overflow".to_string()))?;
        hasher.update(&buffer[..read]);
    }
    Ok(ModelArtifactComponentIntegrity {
        sha256: hex::encode(hasher.finalize()),
        length_bytes,
    })
}

fn non_regular_source(path: &Path) -> ModelRuntimeError {
    ModelRuntimeError::LoadError(format!(
        "llama.cpp artifact must be a regular file: {}",
        path.display()
    ))
}

/// The person's own file, held where it is, so that no copy is needed. `None`: it cannot be held and is copied.
#[cfg(windows)]
fn lock_in_place(source_path: &Path) -> Option<RetainedGgufStage> {
    let (held, load_path) = model_folder::hold_in_place(source_path)?;
    Some(RetainedGgufStage {
        immutability_guard: Some(held),
        _directory: None,
        original_path: None,
        load_path,
    })
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn create_writable_stage(_length: u64) -> Result<(File, RetainedGgufStage), ModelRuntimeError> {
    use std::{ffi::CString, os::fd::FromRawFd};

    let name = CString::new("handshake-llama-model.gguf").expect("static memfd name has no NUL");
    // SAFETY: `name` is a live NUL-terminated C string. memfd_create does not
    // retain the pointer and returns a newly owned descriptor on success.
    let raw_fd =
        unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    if raw_fd < 0 {
        return Err(ModelRuntimeError::LoadError(format!(
            "failed to create sealable llama.cpp memfd stage: {}",
            std::io::Error::last_os_error()
        )));
    }
    // SAFETY: memfd_create returned a fresh owned descriptor and this File is
    // its sole Rust owner.
    let file = unsafe { File::from_raw_fd(raw_fd) };
    Ok((
        file,
        RetainedGgufStage {
            immutability_guard: None,
            _directory: None,
            original_path: None,
            load_path: PathBuf::new(),
        },
    ))
}

#[cfg(windows)]
fn create_writable_stage(length: u64) -> Result<(File, RetainedGgufStage), ModelRuntimeError> {
    let folder = model_folder::stage_folder(length)?;
    let directory = Builder::new()
        .prefix(model_folder::STAGE_PREFIX)
        .tempdir_in(&folder)
        .map_err(|error| {
            ModelRuntimeError::LoadError(format!(
                "failed to create private llama.cpp staging directory: {error}"
            ))
        })?;
    let staged_path = directory.path().join("model.gguf");
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    let staged = options.open(&staged_path).map_err(|error| {
        ModelRuntimeError::LoadError(format!(
            "failed to create private llama.cpp staged artifact: {error}"
        ))
    })?;
    Ok((
        staged,
        RetainedGgufStage {
            immutability_guard: None,
            _directory: Some(directory),
            original_path: Some(staged_path.clone()),
            load_path: staged_path,
        },
    ))
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
fn create_writable_stage(_length: u64) -> Result<(File, RetainedGgufStage), ModelRuntimeError> {
    Err(ModelRuntimeError::LoadError(
        "llama.cpp exact-byte staging is unsupported on this Unix target; a sealed fresh-offset descriptor path is required"
            .to_string(),
    ))
}

#[cfg(not(any(unix, windows)))]
fn create_writable_stage(_length: u64) -> Result<(File, RetainedGgufStage), ModelRuntimeError> {
    Err(ModelRuntimeError::LoadError(
        "llama.cpp exact-byte staging is unsupported on this platform".to_string(),
    ))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn finalize_writable_stage(
    mut stage: RetainedGgufStage,
    mut staged: File,
) -> Result<RetainedGgufStage, ModelRuntimeError> {
    staged.seek(SeekFrom::Start(0)).map_err(|error| {
        ModelRuntimeError::LoadError(format!(
            "failed to rewind llama.cpp memfd stage before sealing: {error}"
        ))
    })?;
    seal_linux_memfd(&staged)?;
    stage.immutability_guard = Some(staged);
    bind_retained_load_path(&mut stage)?;
    Ok(stage)
}

#[cfg(windows)]
fn finalize_writable_stage(
    mut stage: RetainedGgufStage,
    staged: File,
) -> Result<RetainedGgufStage, ModelRuntimeError> {
    drop(staged);
    let original_path = stage.original_path.as_ref().ok_or_else(|| {
        ModelRuntimeError::LoadError("llama.cpp named stage path is missing".to_string())
    })?;
    set_staged_read_only(original_path)?;
    // Readers only: llama.cpp opens it, writers, replacement and deletion are refused.
    stage.immutability_guard = Some(model_folder::open_held(original_path).map_err(|error| {
        ModelRuntimeError::LoadError(format!(
            "failed to lock staged llama.cpp artifact against mutation: {error}"
        ))
    })?);
    bind_retained_load_path(&mut stage)?;
    Ok(stage)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
fn finalize_writable_stage(
    _stage: RetainedGgufStage,
    _staged: File,
) -> Result<RetainedGgufStage, ModelRuntimeError> {
    Err(ModelRuntimeError::LoadError(
        "llama.cpp exact-byte staging is unsupported on this Unix target".to_string(),
    ))
}

#[cfg(not(any(unix, windows)))]
fn finalize_writable_stage(
    _stage: RetainedGgufStage,
    _staged: File,
) -> Result<RetainedGgufStage, ModelRuntimeError> {
    Err(ModelRuntimeError::LoadError(
        "llama.cpp exact-byte staging is unsupported on this platform".to_string(),
    ))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn seal_linux_memfd(file: &File) -> Result<(), ModelRuntimeError> {
    use std::os::fd::AsRawFd;

    let required = libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
    // SAFETY: fcntl operates on the live owned memfd and the command's third
    // argument is the documented integer seal bitmask.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, required) } < 0 {
        return Err(ModelRuntimeError::LoadError(format!(
            "failed to seal llama.cpp memfd stage: {}",
            std::io::Error::last_os_error()
        )));
    }
    // SAFETY: F_GET_SEALS takes no variadic payload and only reads seal state
    // from the live descriptor.
    let actual = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GET_SEALS) };
    if actual != required {
        return Err(ModelRuntimeError::LoadError(format!(
            "llama.cpp memfd stage seal verification failed: required {required:#x}, got {actual:#x}"
        )));
    }
    Ok(())
}

fn open_source_once(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A path swapped from a regular file to a FIFO/device between the
        // preflight and open cannot block model boot. Post-open metadata remains
        // authoritative and rejects every non-regular descriptor.
        options.custom_flags(libc::O_NONBLOCK);
    }
    options.open(path)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn bind_retained_load_path(stage: &mut RetainedGgufStage) -> Result<(), ModelRuntimeError> {
    use std::os::{fd::AsRawFd, unix::fs::MetadataExt};

    let guard = stage.immutability_guard.as_ref().ok_or_else(|| {
        ModelRuntimeError::LoadError(
            "llama.cpp staged descriptor guard was not established".to_string(),
        )
    })?;
    let load_path = retained_descriptor_path(guard.as_raw_fd());
    let expected = guard.metadata().map_err(|error| {
        ModelRuntimeError::LoadError(format!(
            "failed to inspect retained llama.cpp descriptor: {error}"
        ))
    })?;
    let alias = fs::metadata(&load_path).map_err(|error| {
        ModelRuntimeError::LoadError(format!(
            "retained llama.cpp descriptor path {} is unavailable: {error}",
            load_path.display()
        ))
    })?;
    if expected.dev() != alias.dev() || expected.ino() != alias.ino() {
        return Err(ModelRuntimeError::LoadError(
            "retained llama.cpp descriptor path did not resolve to the staged inode".to_string(),
        ));
    }

    let sealed_alias = fs::metadata(&load_path).map_err(|error| {
        ModelRuntimeError::LoadError(format!(
            "sealed llama.cpp descriptor became unavailable: {error}"
        ))
    })?;
    if expected.dev() != sealed_alias.dev() || expected.ino() != sealed_alias.ino() {
        return Err(ModelRuntimeError::LoadError(
            "sealed llama.cpp descriptor path changed inode".to_string(),
        ));
    }
    stage.load_path = load_path;
    Ok(())
}

#[cfg(all(unix, any(target_os = "linux", target_os = "android")))]
fn retained_descriptor_path(raw_fd: std::os::fd::RawFd) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{raw_fd}"))
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn bind_retained_load_path(_stage: &mut RetainedGgufStage) -> Result<(), ModelRuntimeError> {
    Ok(())
}

#[cfg(windows)]
fn set_staged_read_only(path: &Path) -> Result<(), ModelRuntimeError> {
    let mut permissions = fs::metadata(path)
        .map_err(|error| {
            ModelRuntimeError::LoadError(format!(
                "failed to inspect staged llama.cpp permissions: {error}"
            ))
        })?
        .permissions();
    permissions.set_readonly(true);
    fs::set_permissions(path, permissions).map_err(|error| {
        ModelRuntimeError::LoadError(format!(
            "failed to make staged llama.cpp artifact read-only: {error}"
        ))
    })
}
