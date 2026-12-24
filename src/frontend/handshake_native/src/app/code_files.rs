//! What a person does to files of the code folder, without the screen toolkit: new, rename, delete to the
//! Recycle Bin, and the code index of the folder.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use super::code_documents::plain;
use crate::local_account::AuthenticatedContext;

/// Names that Windows would turn into another file, or that are no single file name.
pub(super) fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name == "." || name == ".." {
        return Err("Type a name.".to_owned());
    }
    if name.chars().any(|c| c.is_control() || r#"\/<>:"|?*"#.contains(c)) {
        return Err(r#"A name cannot contain \ / < > : " | ? or *."#.to_owned());
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err("A name cannot end with a dot or a space.".to_owned());
    }
    let stem = name.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    let numbered = stem.len() == 4
        && (stem.starts_with("COM") || stem.starts_with("LPT"))
        && stem.ends_with(|c: char| c.is_ascii_digit() && c != '0');
    if numbered || ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str()) {
        return Err(format!("Windows keeps the name {stem} for a device."));
    }
    Ok(())
}

/// A new empty file; an existing one is never touched.
pub(super) fn new_file(dir: &Path, name: &str) -> Result<PathBuf, String> {
    check_name(name)?;
    let path = dir.join(name);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|error| format!("Cannot create {name}: {error}"))?;
    Ok(path)
}

pub(super) fn new_folder(dir: &Path, name: &str) -> Result<PathBuf, String> {
    check_name(name)?;
    let path = dir.join(name);
    std::fs::create_dir(&path).map_err(|error| format!("Cannot create {name}: {error}"))?;
    Ok(path)
}

#[cfg(windows)]
fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain([0]).collect()
}

/// Move without replacing: what is already under the new name stays.
#[cfg(windows)]
fn move_without_replacing(from: &Path, to: &Path) -> std::io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let (from, to) = (wide(from), wide(to));
    // SAFETY: both are NUL-terminated wide strings that live through the call.
    let moved = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) };
    if moved == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
fn move_without_replacing(from: &Path, to: &Path) -> std::io::Result<()> {
    if to.exists() {
        return Err(std::io::ErrorKind::AlreadyExists.into());
    }
    std::fs::rename(from, to)
}

pub(super) fn rename(path: &Path, new_name: &str) -> Result<PathBuf, String> {
    check_name(new_name)?;
    let target = path.parent().ok_or("This cannot be renamed.")?.join(new_name);
    move_without_replacing(path, &target).map_err(|error| format!("Cannot rename to {new_name}: {error}"))?;
    Ok(target)
}

/// Into the Windows Recycle Bin, or not at all: what Windows could only delete for good stays where it is.
#[cfg(windows)]
pub(super) fn delete_to_recycle_bin(path: &Path) -> Result<(), String> {
    let shown = PathBuf::from(plain(path));
    let name = shown.file_name().and_then(|name| name.to_str()).unwrap_or_default().to_owned();
    // A name Windows rewrites would delete a different file.
    if !shown.is_absolute() || check_name(&name).is_err() {
        return Err(format!("{name} cannot be moved to the Recycle Bin from here. It was not deleted."));
    }
    // Refused before the call: on network and removable drives Windows deletes for good.
    if !shown.parent().is_some_and(on_fixed_drive) {
        return Err(format!(
            "{name} is on a network or removable drive, which has no Recycle Bin. It was not deleted."
        ));
    }
    // A thread of its own: the shell needs a COM apartment.
    let outcome = std::thread::spawn(move || recycle::into_the_bin(&shown))
        .join()
        .unwrap_or_else(|_| Err("the Windows shell call ended early".to_owned()));
    let still_there = path.symlink_metadata().is_ok();
    match outcome {
        Ok(recycle::Outcome::Refused) => Err(format!(
            "{name} cannot go to the Recycle Bin (it is too large, or this drive has none). It was not deleted."
        )),
        Ok(recycle::Outcome::ForGood) => {
            Err(format!("Windows deleted {name} for good: it did not go to the Recycle Bin."))
        }
        Ok(recycle::Outcome::Moved) if !still_there => Ok(()),
        Ok(recycle::Outcome::Moved) => Err(format!("{name} was not moved to the Recycle Bin.")),
        Err(why) => Err(format!("{name} was not moved to the Recycle Bin: {why}")),
    }
}

/// Whether `dir` is on a drive built into this computer. Unknown counts as not.
#[cfg(windows)]
fn on_fixed_drive(dir: &Path) -> bool {
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumePathNameW};
    // `DRIVE_FIXED` of the Windows headers.
    const DRIVE_FIXED: u32 = 3;
    let dir = wide(dir);
    let mut volume = [0_u16; 1024];
    // SAFETY: `dir` ends in NUL, and the length passed is that of `volume`.
    unsafe {
        GetVolumePathNameW(dir.as_ptr(), volume.as_mut_ptr(), volume.len() as u32) != 0
            && GetDriveTypeW(volume.as_ptr()) == DRIVE_FIXED
    }
}

/// `IFileOperation` asks before each delete and says whether the item goes to the bin. Without that
/// answer Windows deletes for good what the bin cannot take.
#[cfg(windows)]
mod recycle {
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use ::windows::Win32::Foundation::E_ABORT;
    use ::windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
    };
    use ::windows::Win32::UI::Shell::{
        FileOperation, IFileOperation, IFileOperationProgressSink, IFileOperationProgressSink_Impl, IShellItem,
        SHCreateItemFromParsingName, FOFX_RECYCLEONDELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI,
        FOF_SILENT, TSF_DELETE_RECYCLE_IF_POSSIBLE,
    };
    use windows_core::{implement, Ref, HRESULT, PCWSTR};

    pub(super) enum Outcome {
        Moved,
        /// Windows had no place for it in the bin; the delete was stopped.
        Refused,
        ForGood,
    }

    #[derive(Default)]
    struct Seen {
        refused: AtomicBool,
        for_good: AtomicBool,
    }

    #[implement(IFileOperationProgressSink)]
    struct OnlyIntoTheBin {
        seen: Arc<Seen>,
    }

    impl IFileOperationProgressSink_Impl for OnlyIntoTheBin_Impl {
        fn PreDeleteItem(&self, flags: u32, _item: Ref<'_, IShellItem>) -> windows_core::Result<()> {
            if flags & TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32 == 0 {
                self.seen.refused.store(true, Ordering::SeqCst);
                return Err(E_ABORT.into());
            }
            Ok(())
        }

        fn PostDeleteItem(
            &self,
            _flags: u32,
            _item: Ref<'_, IShellItem>,
            deleted: HRESULT,
            in_the_bin: Ref<'_, IShellItem>,
        ) -> windows_core::Result<()> {
            if deleted.is_ok() && in_the_bin.is_null() {
                self.seen.for_good.store(true, Ordering::SeqCst);
            }
            Ok(())
        }

        fn StartOperations(&self) -> windows_core::Result<()> {
            Ok(())
        }
        fn FinishOperations(&self, _: HRESULT) -> windows_core::Result<()> {
            Ok(())
        }
        fn PreRenameItem(&self, _: u32, _: Ref<'_, IShellItem>, _: &PCWSTR) -> windows_core::Result<()> {
            Ok(())
        }
        fn PostRenameItem(
            &self,
            _: u32,
            _: Ref<'_, IShellItem>,
            _: &PCWSTR,
            _: HRESULT,
            _: Ref<'_, IShellItem>,
        ) -> windows_core::Result<()> {
            Ok(())
        }
        fn PreMoveItem(
            &self,
            _: u32,
            _: Ref<'_, IShellItem>,
            _: Ref<'_, IShellItem>,
            _: &PCWSTR,
        ) -> windows_core::Result<()> {
            Ok(())
        }
        fn PostMoveItem(
            &self,
            _: u32,
            _: Ref<'_, IShellItem>,
            _: Ref<'_, IShellItem>,
            _: &PCWSTR,
            _: HRESULT,
            _: Ref<'_, IShellItem>,
        ) -> windows_core::Result<()> {
            Ok(())
        }
        fn PreCopyItem(
            &self,
            _: u32,
            _: Ref<'_, IShellItem>,
            _: Ref<'_, IShellItem>,
            _: &PCWSTR,
        ) -> windows_core::Result<()> {
            Ok(())
        }
        fn PostCopyItem(
            &self,
            _: u32,
            _: Ref<'_, IShellItem>,
            _: Ref<'_, IShellItem>,
            _: &PCWSTR,
            _: HRESULT,
            _: Ref<'_, IShellItem>,
        ) -> windows_core::Result<()> {
            Ok(())
        }
        fn PreNewItem(&self, _: u32, _: Ref<'_, IShellItem>, _: &PCWSTR) -> windows_core::Result<()> {
            Ok(())
        }
        fn PostNewItem(
            &self,
            _: u32,
            _: Ref<'_, IShellItem>,
            _: &PCWSTR,
            _: &PCWSTR,
            _: u32,
            _: HRESULT,
            _: Ref<'_, IShellItem>,
        ) -> windows_core::Result<()> {
            Ok(())
        }
        fn UpdateProgress(&self, _: u32, _: u32) -> windows_core::Result<()> {
            Ok(())
        }
        fn ResetTimer(&self) -> windows_core::Result<()> {
            Ok(())
        }
        fn PauseTimer(&self) -> windows_core::Result<()> {
            Ok(())
        }
        fn ResumeTimer(&self) -> windows_core::Result<()> {
            Ok(())
        }
    }

    pub(super) fn into_the_bin(path: &Path) -> Result<Outcome, String> {
        // SAFETY: the thread is new, and the apartment is left after every COM object is released.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok().map_err(|error| error.to_string())?;
        let outcome = delete(path);
        // SAFETY: pairs with the call above.
        unsafe { CoUninitialize() };
        outcome
    }

    fn delete(path: &Path) -> Result<Outcome, String> {
        let wide = super::wide(path);
        let seen = Arc::new(Seen::default());
        let sink: IFileOperationProgressSink = OnlyIntoTheBin { seen: Arc::clone(&seen) }.into();
        // SAFETY: `wide` is NUL-terminated and lives through the calls.
        let done: windows_core::Result<()> = unsafe {
            (|| -> windows_core::Result<()> {
                let operation: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
                operation.SetOperationFlags(
                    FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT | FOFX_RECYCLEONDELETE,
                )?;
                let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None)?;
                operation.DeleteItem(&item, &sink)?;
                operation.PerformOperations()
            })()
        };
        if seen.refused.load(Ordering::SeqCst) {
            return Ok(Outcome::Refused);
        }
        if seen.for_good.load(Ordering::SeqCst) {
            return Ok(Outcome::ForGood);
        }
        done.map(|()| Outcome::Moved).map_err(|error| error.to_string())
    }
}

#[cfg(not(windows))]
pub(super) fn delete_to_recycle_bin(_path: &Path) -> Result<(), String> {
    Err("Deleting to the Recycle Bin is available on Windows.".to_owned())
}

/// Changes go only into the opened folder `root`: a link that leads out of it is no way in.
pub(super) fn keep_inside(root: Option<&Path>, dir: Option<&Path>) -> Result<(), String> {
    match (root, dir) {
        (Some(root), Some(dir)) if is_inside(root, dir) => Ok(()),
        _ => Err("That is outside the opened folder. Nothing was changed.".to_owned()),
    }
}

/// `path` really is inside `root`; a link that leads out is not.
pub(super) fn is_inside(root: &Path, path: &Path) -> bool {
    matches!(
        (root.canonicalize(), path.canonicalize()),
        (Ok(root), Ok(path)) if path.starts_with(&root)
    )
}

/// Files the index will look at, for the progress line. The server does not report its own progress.
pub(super) fn count_files(root: &Path, stop: &std::sync::atomic::AtomicBool) -> usize {
    let mut dirs = vec![root.to_path_buf()];
    let mut files = 0;
    while let Some(dir) = dirs.pop() {
        if stop.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_file() {
                files += 1;
            } else if kind.is_dir() && !["", ".git", "node_modules", "target"].contains(&entry.file_name().to_str().unwrap_or_default()) {
                dirs.push(entry.path());
            }
        }
    }
    files
}

/// Where and as whom the index is asked.
#[derive(Clone)]
pub(super) struct IndexServer {
    pub(super) base_url: String,
    pub(super) workspace_id: String,
    pub(super) session_run_id: String,
    pub(super) account: Option<Arc<AuthenticatedContext>>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Indexed {
    pub(super) symbols: u64,
    pub(super) files: u64,
    pub(super) unchanged: u64,
    pub(super) failed: u64,
}

/// What the screen tells a running index task, and what the task says back.
#[derive(Default)]
pub(super) struct IndexRun {
    /// The person pressed Stop.
    pub(super) stop: AtomicBool,
    /// The server answers only when it is done and cannot be told to stop.
    pub(super) waits_for_end: AtomicBool,
    /// Files done and files in all, while the server says.
    pub(super) progress: Mutex<Option<(u64, Option<u64>)>>,
}

#[derive(Debug)]
pub(super) enum IndexEnd {
    /// The workspace's index is of this other folder; the person decides before it is replaced.
    OtherFolder(String),
    Finished(Indexed),
    /// Stopped by the server; what was indexed up to then is kept.
    Stopped,
    /// Stop was pressed before the server was asked to index.
    NotStarted,
}

/// A status question or a Stop is answered soon; only the indexing itself may take long.
const SHORT: Duration = Duration::from_secs(10);
const ASK_PROGRESS_EVERY: Duration = Duration::from_secs(1);
/// Status questions without an answer before the app stops waiting.
const GIVE_UP_AFTER: u32 = 30;

fn same_folder(a: &str, b: &str) -> bool {
    let normal = |path: &str| {
        let path = path.replace('\\', "/");
        let path = path.strip_prefix("//?/").unwrap_or(&path).trim_end_matches('/');
        if cfg!(windows) {
            path.to_lowercase()
        } else {
            path.to_owned()
        }
    };
    normal(a) == normal(b)
}

fn indexed(answer: &Value, files: &str) -> Indexed {
    let number = |name: &str| answer[name].as_u64().unwrap_or_default();
    Indexed {
        symbols: number("symbol_count"),
        files: number(files),
        unchanged: number("files_unchanged"),
        failed: number("files_failed"),
    }
}

impl IndexServer {
    /// The answer and its status; the body of a refusal may be empty.
    async fn send(
        &self,
        request: impl FnOnce(&reqwest::Client, String) -> reqwest::RequestBuilder,
    ) -> Result<(reqwest::StatusCode, Value), String> {
        use crate::backend_client as headers;
        // Indexing a large folder takes longer than the time limit of the shared client.
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(SHORT)
            .build()
            .map_err(|error| error.to_string())?;
        let builder = request(&client, self.base_url.trim_end_matches('/').to_owned())
            .header(headers::HSK_HEADER_ACTOR_ID, headers::DOC_ACTOR_ID)
            .header(headers::HSK_HEADER_ACTOR_KIND, headers::DOC_ACTOR_KIND)
            .header(headers::HSK_HEADER_KERNEL_TASK_RUN_ID, format!("native-code-index-{}", self.workspace_id))
            .header(headers::HSK_HEADER_SESSION_RUN_ID, &self.session_run_id);
        let request = match &self.account {
            Some(account) => account.authorize(builder)?,
            None => builder.build().map_err(|error| error.to_string())?,
        };
        let response = client.execute(request).await.map_err(|error| error.to_string())?;
        if let Some(account) = &self.account {
            account.observe_status(response.status());
        }
        let status = response.status();
        let body = response.json::<Value>().await;
        match body {
            Ok(body) => Ok((status, body)),
            Err(error) if status.is_success() => Err(error.to_string()),
            Err(_) => Ok((status, Value::Null)),
        }
    }

    fn index_url(&self, base: &str, tail: &str) -> String {
        format!("{base}/workspaces/{}/code-nav/index{tail}", self.workspace_id)
    }

    async fn status(&self) -> Result<(reqwest::StatusCode, Value), String> {
        self.send(|client, base| client.get(self.index_url(&base, "/status")).timeout(SHORT)).await
    }

    /// Index the folder. `replace` once the person agreed to replace the index of another folder.
    pub(super) async fn index(&self, root: &Path, replace: bool, run: &IndexRun) -> Result<IndexEnd, String> {
        let root = plain(root);
        if !replace {
            if let Some(other) = self.indexed_folder().await?.filter(|other| !same_folder(other, &root)) {
                return Ok(IndexEnd::OtherFolder(other));
            }
        }
        // A server with a status route starts at once and takes a Stop; the older one answers at the end.
        if !matches!(self.status().await, Ok((status, _)) if status.is_success()) {
            run.waits_for_end.store(true, Ordering::SeqCst);
        }
        if run.stop.load(Ordering::SeqCst) {
            return Ok(IndexEnd::NotStarted);
        }
        let body = serde_json::json!({ "root_path": root, "background": true });
        let (status, answer) = self
            .send(|client, base| client.post(self.index_url(&base, "")).json(&body))
            .await?;
        let started = status == reqwest::StatusCode::ACCEPTED
            || (status == reqwest::StatusCode::CONFLICT && answer["error"] == "index_running");
        if started {
            if let Some(run_id) = answer["run_id"].as_str() {
                run.waits_for_end.store(false, Ordering::SeqCst);
                return self.follow(run_id, run).await;
            }
        }
        if status == reqwest::StatusCode::OK {
            return Ok(IndexEnd::Finished(indexed(&answer, "files_indexed")));
        }
        Err(format!("the server answered {status}"))
    }

    /// Ask how far a started run is until it ends; pass a Stop on to it.
    async fn follow(&self, run_id: &str, run: &IndexRun) -> Result<IndexEnd, String> {
        let mut stop_sent = false;
        let mut unanswered = 0;
        loop {
            if !stop_sent && run.stop.load(Ordering::SeqCst) {
                let body = serde_json::json!({ "run_id": run_id });
                let sent = self
                    .send(|client, base| client.post(self.index_url(&base, "/stop")).timeout(SHORT).json(&body))
                    .await;
                // `not_running` (409): it ended by itself, and the status says how.
                stop_sent = sent.is_ok_and(|(status, _)| {
                    status.is_success() || status == reqwest::StatusCode::CONFLICT
                });
            }
            tokio::time::sleep(ASK_PROGRESS_EVERY).await;
            let answer = match self.status().await {
                Ok((status, answer)) if status.is_success() => answer,
                _ => {
                    unanswered += 1;
                    if unanswered >= GIVE_UP_AFTER {
                        return Err("the server no longer answers; it may still be indexing".to_owned());
                    }
                    continue;
                }
            };
            unanswered = 0;
            if answer["run_id"].as_str() != Some(run_id) {
                return Err("the server no longer knows this run and did not say how it ended".to_owned());
            }
            *run.progress.lock().unwrap_or_else(|error| error.into_inner()) =
                Some((answer["files_done"].as_u64().unwrap_or_default(), answer["files_total"].as_u64()));
            match answer["state"].as_str() {
                Some("running" | "stopping") => {}
                Some("stopped") => return Ok(IndexEnd::Stopped),
                Some("completed") => return Ok(IndexEnd::Finished(indexed(&answer, "files_done"))),
                _ => {
                    let why = answer["error"].as_str().unwrap_or("the server gave no reason");
                    return Err(why.to_owned());
                }
            }
        }
    }

    /// The folder this workspace's code index was made from, if it has one.
    pub(super) async fn indexed_folder(&self) -> Result<Option<String>, String> {
        let (status, answer) = self
            .send(|client, base| {
                client
                    .get(format!("{base}/knowledge/ingestion/roots"))
                    .query(&[("workspace_id", self.workspace_id.as_str())])
                    .timeout(SHORT)
            })
            .await?;
        if !status.is_success() {
            return Err(format!("the server answered {status}"));
        }
        let roots = answer["roots"].as_array().ok_or("the server did not list its sources")?;
        Ok(roots.iter().find_map(|root| {
            let folder = root["display_name"].as_str()?.strip_prefix("code-nav-index")?;
            Some(folder.trim().to_owned())
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_and_rename_never_replace_and_delete_takes_only_the_named_file() {
        let folder = tempfile::tempdir().unwrap();
        let dir = folder.path();
        let a = new_file(dir, "a.rs").unwrap();
        std::fs::write(&a, "kept").unwrap();
        assert!(new_file(dir, "a.rs").is_err());
        let b = new_file(dir, "b.rs").unwrap();
        assert!(rename(&b, "a.rs").is_err());
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "kept");
        assert!(b.exists());
        for name in ["..", "x/y", "a.rs.", "a.rs ", "nul.txt", "COM1"] {
            assert!(check_name(name).is_err(), "{name}");
        }
        assert!(keep_inside(Some(dir), Some(dir)).is_ok());
        assert!(keep_inside(Some(dir), dir.parent()).is_err());
        let c = rename(&b, "c.rs").unwrap();
        assert!(c.exists() && !b.exists());
        // Puts one small file into the Recycle Bin of the person running the tests.
        #[cfg(windows)]
        {
            assert!(!on_fixed_drive(Path::new(r"\\localhost\hsk-no-such-share")), "a network share has no bin");
            delete_to_recycle_bin(&c).unwrap();
            assert!(!c.exists() && a.exists());
        }
    }
}
