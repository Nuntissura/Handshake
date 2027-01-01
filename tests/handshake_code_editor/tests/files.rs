use std::fs;
use std::path::Path;
use std::time::Duration;

use document_state::file_meta::Eol;
use handshake_code_editor_files::*;
use handshake_text_mechanics::buffer::TextBuffer;

fn unsaved(path: &Path) -> Unsaved {
    Unsaved {
        key: "a".to_owned(),
        path: path.to_string_lossy().into_owned(),
        workspace_id: "w".to_owned(),
        hash: None,
        bom: false,
        mixed_new_lines: false,
        crlf: false,
        text: String::new(),
        file: Default::default(),
    }
}

fn texts(dir: &Path) -> Vec<String> {
    let mut texts: Vec<String> = records_to_restore(dir, "w").into_iter().map(|record| record.text).collect();
    texts.sort();
    texts
}

/// PROT-050
#[test]
fn unsaved_code_is_kept_beside_the_project_and_comes_back() {
    let (project, copies) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let file = project.path().join("a.rs");
    fs::write(&file, "saved\n").unwrap();
    let mut keeper = Keeper::default();
    keeper.write(copies.path(), unsaved(&file), TextBuffer::new("saved\ntyped\n"));
    assert!(keeper.flush(Duration::from_secs(10)));
    std::mem::forget(keeper); // a crash: nothing is tidied up

    assert_eq!(texts(copies.path()), ["saved\ntyped\n"]);
    assert_eq!(fs::read(&file).unwrap(), b"saved\n");
    assert_eq!(fs::read_dir(project.path()).unwrap().count(), 1);

    fs::write(&file, "saved\ntyped\n").unwrap();
    assert!(texts(copies.path()).is_empty(), "saved text is not offered again");
}

/// PROT-051
#[test]
fn closing_before_the_old_copies_are_read_keeps_them_and_the_new_text() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("a.rs");
    let copies = folder.path().join("copies");
    fs::create_dir(&copies).unwrap();
    let old = Unsaved { text: "old\n".to_owned(), ..unsaved(&file) };
    fs::write(copies.join("earlier.json"), serde_json::to_vec(&old).unwrap()).unwrap();

    let mut keeper = Keeper::default();
    keeper.write(&copies, unsaved(&file), TextBuffer::new("new\n"));
    assert!(keeper.flush(Duration::from_secs(10)));
    assert_eq!(texts(&copies), ["new\n", "old\n"]);
}

/// PROT-057, and the other answers that only the person gives.
#[test]
fn a_model_does_not_decide_about_unsaved_code() {
    for decision in [Decision::DiscardUnsaved, Decision::OverwriteOutsideChange, Decision::PickSaveTarget] {
        assert!(decision.refused(true).is_some());
        assert!(decision.refused(false).is_none());
    }
}

/// PROT-066
#[test]
fn a_save_does_not_overwrite_another_programs_change() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("a.rs");
    fs::write(&file, "opened\n").unwrap();
    let opened = read_text_file(&file).unwrap().form;
    let open = Baselines::default();
    open.set("a", opened);
    let save = |text: &str| {
        open.save("a", &file, open.get("a"), text, Eol::Lf, |bytes, still| atomic_save(&file, bytes, still))
    };
    save("mine\n").unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"mine\n");

    fs::write(&file, "theirs\n").unwrap();
    assert!(save("mine again\n").unwrap_err().starts_with(CHANGED_ON_DISK));
    // Also when the other program writes between the comparison and the replacement.
    assert!(atomic_save(&file, b"mine again\n", Some(opened.hash)).unwrap_err().starts_with(CHANGED_ON_DISK));
    assert_eq!(fs::read(&file).unwrap(), b"theirs\n");

    let look_at = |dirty| {
        let (_, disk) = look(&file, None).unwrap();
        let mut watch = Watch::default();
        let seen = watch.seen("a", &file, disk, open.get("a").unwrap(), dirty);
        (seen, watch.conflicts.len())
    };
    assert_eq!(look_at(true), (Seen::Ask, 1));
    assert!(matches!(look_at(false), (Seen::Reload(disk), 0) if disk.text == "theirs\n"));
}

/// Windows error 1177: the old file already has the backup name, and the new one did not take its place.
#[cfg(windows)]
struct StopsHalfway {
    can_restore: bool,
}

#[cfg(windows)]
impl FileReplacer for StopsHalfway {
    fn replace(&mut self, replaced: &Path, _: &Path, backup: &Path) -> std::io::Result<()> {
        fs::rename(replaced, backup)?;
        Err(std::io::Error::from_raw_os_error(1177))
    }

    fn move_replace(&mut self, source: &Path, target: &Path) -> std::io::Result<()> {
        if !self.can_restore {
            return Err(std::io::Error::from_raw_os_error(5));
        }
        fs::rename(source, target)
    }
}

/// PROT-067
#[cfg(windows)]
#[test]
fn a_replacement_that_stops_halfway_loses_neither_text() {
    for can_restore in [true, false] {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("a.rs");
        fs::write(&file, "old").unwrap();
        atomic_save_with(&mut StopsHalfway { can_restore }, &file, b"new", None).unwrap_err();

        assert_eq!(file.exists(), can_restore);
        let mut left: Vec<Vec<u8>> =
            fs::read_dir(folder.path()).unwrap().map(|entry| fs::read(entry.unwrap().path()).unwrap()).collect();
        left.sort();
        assert_eq!(left, [b"new".to_vec(), b"old".to_vec()]);
        if can_restore {
            assert_eq!(fs::read(&file).unwrap(), b"old");
        }
    }
}

/// PROT-083
#[test]
fn new_rename_and_delete_touch_only_the_named_file() {
    let folder = tempfile::tempdir().unwrap();
    let dir = folder.path();
    let kept = new_file(dir, "kept.rs").unwrap();
    fs::write(&kept, "kept").unwrap();
    assert!(new_file(dir, "kept.rs").is_err());
    let other = new_file(dir, "other.rs").unwrap();
    assert!(rename(&other, "kept.rs").is_err());
    assert!(other.exists());
    // Windows drops a trailing dot, so this name would be the kept file.
    assert!(new_file(dir, "kept.rs.").is_err());
    assert!(keep_inside(Some(dir), dir.parent()).is_err());

    let renamed = rename(&other, "renamed.rs").unwrap();
    assert!(renamed.exists() && !other.exists());
    #[cfg(windows)]
    {
        delete_to_recycle_bin(&renamed).unwrap();
        assert!(!renamed.exists());
        remove_from_recycle_bin(&renamed);
    }
    assert_eq!(fs::read(&kept).unwrap(), b"kept");
}

/// Takes this check's own file out of the bin again. The bin keeps `$I<name>` with the original path beside
/// the content in `$R<name>`.
#[cfg(windows)]
fn remove_from_recycle_bin(original: &Path) {
    let original = plain(original);
    // The bin writes the long form of the path; the temporary folder's own name is the same in both.
    let own: Vec<_> = original.rsplitn(3, '\\').take(2).collect();
    let path: Vec<u8> =
        format!("{}\\{}", own[1], own[0]).encode_utf16().flat_map(u16::to_le_bytes).collect();
    let bin = Path::new(&original[..3]).join("$Recycle.Bin");
    let mut removed = 0;
    for account in fs::read_dir(bin).unwrap().flatten() {
        let Ok(entries) = fs::read_dir(account.path()) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(id) = name.strip_prefix("$I") else { continue };
            if fs::read(entry.path()).is_ok_and(|info| info.windows(path.len()).any(|part| part == path)) {
                fs::remove_file(account.path().join(format!("$R{id}"))).unwrap();
                fs::remove_file(entry.path()).unwrap();
                removed += 1;
            }
        }
    }
    assert_eq!(removed, 1);
}
