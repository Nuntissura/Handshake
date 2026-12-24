//! Folder import for Atelier Ingest. The person picks a folder in the Windows folder window; this
//! module reads its pictures and sends their bytes to the backend, one at a time. No path leaves the
//! desktop, so no other caller of the backend can make it read a folder.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

use crate::backend_client::{AtelierClient, FolderPictureError};

/// The backend's limits, checked here so that nothing is read or sent only to be refused.
const MAX_PICTURES: usize = 1000;
const MAX_PICTURE_BYTES: u64 = 64 * 1024 * 1024;

/// What a chosen folder offers to the import.
#[derive(Debug)]
pub struct FolderListing {
    /// sha256 of the folder's path: the same folder goes on in its batch.
    pub folder_ref: String,
    pub label: String,
    /// File name in the folder, and the file that is read for it.
    pub pictures: Vec<(String, PathBuf)>,
    /// Name and reason of every picture that is not taken.
    pub refused: Vec<(String, String)>,
    pub other_files: usize,
    pub subfolders: usize,
}

/// Lists the pictures directly in `folder`. Subfolders are not entered. A link is taken only when the
/// file it leads to is inside the folder.
pub fn list_folder(folder: &Path) -> std::io::Result<FolderListing> {
    let root = fs::canonicalize(folder)?;
    let mut pictures = Vec::new();
    let mut refused = Vec::new();
    let (mut other_files, mut subfolders) = (0, 0);
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        // Follows a link, so a linked folder counts as a folder.
        if entry.path().is_dir() {
            subfolders += 1;
            continue;
        }
        let extension = Path::new(&name)
            .extension()
            .map(|extension| extension.to_string_lossy().to_ascii_lowercase());
        if !matches!(extension.as_deref(), Some("png" | "jpg" | "jpeg" | "webp")) {
            other_files += 1;
            continue;
        }
        let file = if entry.file_type()?.is_symlink() {
            match fs::canonicalize(entry.path()) {
                Ok(target) if target.starts_with(&root) => target,
                Ok(_) => {
                    refused.push((name, "link leads out of the folder".to_owned()));
                    continue;
                }
                Err(error) => {
                    refused.push((name, format!("broken link: {error}")));
                    continue;
                }
            }
        } else {
            entry.path()
        };
        if file.is_file() {
            pictures.push((name, file));
        }
    }
    pictures.sort_by_cached_key(|(name, _)| (name.to_ascii_lowercase(), name.clone()));
    for (name, _) in pictures.split_off(pictures.len().min(MAX_PICTURES)) {
        refused.push((name, format!("over the limit of {MAX_PICTURES} pictures")));
    }
    Ok(FolderListing {
        folder_ref: hex::encode(Sha256::digest(root.to_string_lossy().as_bytes())),
        label: root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "folder import".to_owned()),
        pictures,
        refused,
        other_files,
        subfolders,
    })
}

fn read_picture(file: &Path) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    fs::File::open(file)
        .and_then(|file| file.take(MAX_PICTURE_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|error| format!("cannot be read: {error}"))?;
    if bytes.len() as u64 > MAX_PICTURE_BYTES {
        return Err("larger than 64 MiB".to_owned());
    }
    Ok(bytes)
}

/// What the page shows of the import.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderImportView {
    pub running: bool,
    /// "12 of 80" while pictures are sent.
    pub progress: String,
    pub message: String,
    /// Name and reason of every picture that was not taken.
    pub refused: Vec<(String, String)>,
    batch_to_open: Option<String>,
}

#[derive(Debug, Default)]
pub struct FolderImport {
    view: Arc<Mutex<FolderImportView>>,
    stop: Arc<AtomicBool>,
}

impl Drop for FolderImport {
    /// A panel that is rebound to another account must not keep sending for the old one.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

impl FolderImport {
    pub fn view(&self) -> FolderImportView {
        self.view
            .lock()
            .map(|view| view.clone())
            .unwrap_or_default()
    }

    /// The batch to open, once, after an import ended.
    pub fn take_batch_to_open(&self) -> Option<String> {
        self.view.lock().ok()?.batch_to_open.take()
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    pub fn say(&self, message: &str) {
        if let Ok(mut view) = self.view.lock() {
            view.message = message.to_owned();
        }
    }

    /// Opens the folder window off the UI thread and imports what the person chooses. Only the
    /// person's own click may lead here.
    pub fn choose_and_import(&self, client: AtelierClient, ctx: egui::Context) {
        {
            let Ok(mut view) = self.view.lock() else {
                return;
            };
            if view.running {
                return;
            }
            *view = FolderImportView {
                running: true,
                message: "Choosing a folder".to_owned(),
                ..FolderImportView::default()
            };
        }
        self.stop.store(false, Ordering::Release);
        let view = Arc::clone(&self.view);
        let stop = Arc::clone(&self.stop);
        let spawned = std::thread::Builder::new()
            .name("hs-atelier-folder-import".to_owned())
            .spawn(move || {
                let folder = rfd::FileDialog::new()
                    .set_title("Choose a folder of pictures")
                    .pick_folder();
                match folder {
                    Some(folder) => import_folder(&client, &folder, &view, &stop, &ctx),
                    None => update(&view, &ctx, |view| view.message.clear()),
                }
                update(&view, &ctx, |view| view.running = false);
            });
        if spawned.is_err() {
            if let Ok(mut view) = self.view.lock() {
                view.running = false;
                view.message = "The folder window could not be opened".to_owned();
            }
        }
    }
}

fn update(
    view: &Mutex<FolderImportView>,
    ctx: &egui::Context,
    change: impl FnOnce(&mut FolderImportView),
) {
    if let Ok(mut view) = view.lock() {
        change(&mut view);
    }
    ctx.request_repaint();
}

fn import_folder(
    client: &AtelierClient,
    folder: &Path,
    view: &Mutex<FolderImportView>,
    stop: &AtomicBool,
    ctx: &egui::Context,
) {
    let listing = match list_folder(folder) {
        Ok(listing) => listing,
        Err(error) => {
            update(view, ctx, |view| {
                view.message = format!("The folder cannot be read: {error}")
            });
            return;
        }
    };
    let total = listing.pictures.len();
    update(view, ctx, |view| {
        view.refused = listing.refused.clone();
        view.message = "Importing".to_owned();
        view.progress = format!("0 of {total}");
    });
    let (mut taken, mut batch_id, mut ended) = (0, None, None);
    for (index, (name, file)) in listing.pictures.iter().enumerate() {
        if stop.load(Ordering::Acquire) {
            ended = Some("Stopped. Choose the same folder again to go on".to_owned());
            break;
        }
        let sent = read_picture(file)
            .map_err(FolderPictureError::Refused)
            .and_then(|bytes| {
                client.import_folder_picture_blocking(
                    &listing.folder_ref,
                    &listing.label,
                    name,
                    bytes,
                )
            });
        match sent {
            Ok(batch) => {
                taken += 1;
                batch_id = Some(batch);
            }
            Err(FolderPictureError::Refused(reason)) => {
                update(view, ctx, |view| view.refused.push((name.clone(), reason)));
            }
            Err(FolderPictureError::Failed(reason)) => {
                ended = Some(format!(
                    "Stopped: {reason}. Choose the same folder again to go on"
                ));
                break;
            }
        }
        update(view, ctx, |view| {
            view.progress = format!("{} of {total}", index + 1)
        });
    }
    update(view, ctx, |view| {
        let summary = format!("{taken} of {total} pictures in the batch");
        view.message = match ended {
            Some(ended) => format!("{ended}. {summary}"),
            None => summary,
        };
        if listing.other_files > 0 || listing.subfolders > 0 {
            view.message.push_str(&format!(
                ". {} files were not pictures, {} subfolders were not opened",
                listing.other_files, listing.subfolders
            ));
        }
        view.batch_to_open = batch_id;
    });
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn a_link_out_of_the_chosen_folder_is_not_read() {
        let outside = tempfile::tempdir().expect("outside folder");
        let chosen = tempfile::tempdir().expect("chosen folder");
        let secret = outside.path().join("secret.png");
        fs::write(&secret, b"outside").expect("write outside file");
        fs::write(chosen.path().join("own.png"), b"inside").expect("write inside file");
        fs::write(chosen.path().join("notes.txt"), b"text").expect("write other file");
        fs::create_dir(chosen.path().join("more")).expect("create subfolder");
        // Creating a link needs developer mode or an administrator; only the link check needs it.
        let linked = match std::os::windows::fs::symlink_file(
            &secret,
            chosen.path().join("way-out.png"),
        ) {
            Ok(()) => true,
            // ERROR_PRIVILEGE_NOT_HELD
            Err(error) if error.raw_os_error() == Some(1314) => {
                // Written to the stream itself, which the test runner does not capture.
                use std::io::Write as _;
                let _ = writeln!(
                    std::io::stderr(),
                    "SKIPPED the link check of a_link_out_of_the_chosen_folder_is_not_read: this PC cannot create file links"
                );
                false
            }
            Err(error) => panic!("create a file link: {error}"),
        };

        let listing = list_folder(chosen.path()).expect("list the chosen folder");

        let names: Vec<&str> = listing
            .pictures
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(names, ["own.png"]);
        assert_eq!((listing.other_files, listing.subfolders), (1, 1));
        if linked {
            assert_eq!(
                listing.refused,
                [(
                    "way-out.png".to_owned(),
                    "link leads out of the folder".to_owned()
                )]
            );
        }
    }
}
