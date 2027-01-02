//! Earlier versions of files: putting back loses nothing, and the limits and the left out files hold.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use handshake_code_editor_file_history::{Fault, FileKey, FileLeft, History, Limits, Rules, Store, Version, Why};

#[derive(Default)]
struct Memory {
    kept: Mutex<BTreeMap<String, (Version, Vec<u8>)>>,
    is_away: AtomicBool,
}

impl Memory {
    fn reach(&self) -> Result<std::sync::MutexGuard<'_, BTreeMap<String, (Version, Vec<u8>)>>, Fault> {
        if self.is_away.load(Ordering::SeqCst) {
            return Err(Fault::NotReached("The backend is away.".to_owned()));
        }
        Ok(self.kept.lock().unwrap())
    }
}

impl Store for Memory {
    fn versions(&self, file: &FileKey) -> Result<Vec<Version>, Fault> {
        Ok(self.reach()?.values().map(|(version, _)| version).filter(|version| version.file == *file).cloned().collect())
    }
    fn files(&self) -> Result<Vec<FileKey>, Fault> {
        Ok(self.reach()?.values().map(|(version, _)| version.file.clone()).collect())
    }
    fn content(&self, id: &str) -> Result<Vec<u8>, Fault> {
        self.reach()?.get(id).map(|(_, bytes)| bytes.clone()).ok_or_else(|| Fault::Refused("missing".to_owned()))
    }
    fn keep(&self, version: &Version, content: &[u8], replaces: Option<&str>, _: &Limits) -> Result<(), Fault> {
        let mut kept = self.reach()?;
        kept.retain(|id, _| Some(id.as_str()) != replaces);
        kept.insert(version.id.clone(), (version.clone(), content.to_vec()));
        Ok(())
    }
    fn forget(&self, ids: &[String]) -> Result<(), Fault> {
        self.reach()?.retain(|id, _| !ids.contains(id));
        Ok(())
    }
    fn forget_file(&self, file: &FileKey) -> Result<(), Fault> {
        self.reach()?.retain(|_, (version, _)| version.file != *file);
        Ok(())
    }
    fn moved(&self, from: &FileKey, to: &FileKey) -> Result<(), Fault> {
        for (version, _) in self.reach()?.values_mut().filter(|(version, _)| version.file == *from) {
            version.file = to.clone();
        }
        Ok(())
    }
    fn clean(&self, _: &Limits, _: i64) -> Result<(), Fault> {
        Ok(())
    }
}

fn over(store: &Arc<Memory>, limits: Limits) -> History {
    History::new(store.clone(), Rules::new(limits, "*.log").unwrap(), || {}).unwrap()
}

fn history(limits: Limits) -> History {
    over(&Arc::default(), limits)
}

fn done(history: &History) {
    assert!(!history.finish(Duration::from_secs(20)).can_wait());
}

fn key(name: &str) -> FileKey {
    FileKey { project: "p".to_owned(), name: name.to_owned() }
}

fn contents(history: &History, file: &FileKey) -> Vec<String> {
    let versions = history.versions(file).unwrap();
    versions.iter().map(|version| String::from_utf8(history.content(version).unwrap()).unwrap()).collect()
}

const MINUTE: i64 = 60_000;

#[test]
fn putting_back_keeps_what_was_in_the_file() {
    let folder = tempfile::tempdir().unwrap();
    let (path, file) = (folder.path().join("a.txt"), key("a.txt"));
    let history = history(Limits::default());
    std::fs::write(&path, "first").unwrap();
    history.before_save(&file, &path, 0);
    std::fs::write(&path, "second").unwrap();
    history.saved(&file, b"second", 0);
    done(&history);
    // Another program changes the file.
    std::fs::write(&path, "from outside").unwrap();
    let first = history.versions(&file).unwrap().pop().unwrap();
    assert_eq!(first.why, Why::Before);
    history.put_back(&first, &path, MINUTE).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "first");
    assert_eq!(contents(&history, &file), ["first", "from outside", "second", "first"]);
}

#[test]
fn nothing_is_put_back_over_content_that_cannot_be_kept() {
    let folder = tempfile::tempdir().unwrap();
    let (path, file) = (folder.path().join("a.txt"), key("a.txt"));
    let history = history(Limits { file_bytes: 10, ..Limits::default() });
    history.saved(&file, b"small", 0);
    done(&history);
    std::fs::write(&path, "much more than ten bytes").unwrap();
    let small = history.versions(&file).unwrap().pop().unwrap();
    assert!(history.put_back(&small, &path, MINUTE).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "much more than ten bytes");
}

#[test]
fn saves_right_after_each_other_are_one_version() {
    let (history, file) = (history(Limits::default()), key("a.txt"));
    for (at, text) in [(0, "one"), (MINUTE, "two"), (MINUTE + 5000, "three"), (MINUTE + 11_000, "four")] {
        history.saved(&file, text.as_bytes(), at);
    }
    done(&history);
    assert_eq!(contents(&history, &file), ["four", "three", "one"]);
}

#[test]
fn a_store_that_is_away_holds_nothing_up_and_leaves_a_gap_that_shows() {
    let (store, file) = (Arc::new(Memory::default()), key("a.txt"));
    let history = over(&store, Limits { file_bytes: 64 << 20, ..Limits::default() });
    history.saved(&file, b"one", 0);
    done(&history);
    store.is_away.store(true, Ordering::SeqCst);
    history.saved(&file, b"two", MINUTE);
    // This does not fit beside the other in what may wait.
    history.saved(&file, &vec![b'x'; 64 << 20], 2 * MINUTE);
    history.moved(&file, &key("b.txt"));
    let started = std::time::Instant::now();
    let left = history.finish(Duration::from_secs(1));
    assert!(started.elapsed() < Duration::from_secs(3));
    // The rename goes first now, so what waits has the new name.
    assert_eq!(left.renames, [(file.clone(), key("b.txt"))]);
    assert_eq!(left.files, [FileLeft { file: key("b.txt"), waiting: 2, missed: 0 }]);
    let state = history.state(&key("b.txt"));
    assert_eq!((state.waiting, state.trouble.as_deref()), (2, Some("The backend is away.")));
    store.is_away.store(false, Ordering::SeqCst);
    done(&history);
    let moved = key("b.txt");
    assert_eq!(history.finish(Duration::ZERO).files, [FileLeft { file: moved.clone(), waiting: 0, missed: 1 }]);
    history.saved(&moved, b"three", 3 * MINUTE);
    done(&history);
    assert_eq!(contents(&history, &moved), ["three", "two", "one"]);
    let missed: Vec<_> = history.versions(&moved).unwrap().iter().map(|version| version.missed).collect();
    assert_eq!((missed, history.state(&moved).missed), (vec![1, 0, 0], 0));
}

#[test]
fn secrets_and_left_out_files_are_not_kept() {
    let history = history(Limits::default());
    let is_kept = |name: &str, bytes: &[u8]| {
        history.saved(&key(name), bytes, 0);
        done(&history);
        let count = history.versions(&key(name)).unwrap().len();
        assert_eq!(count == 0, history.state(&key(name)).left_out.is_some(), "{name}");
        count > 0
    };
    for name in [".env", "app/.env.local", "keys/server.pem", "home/.ssh/config", "secrets/db.txt", "debug.log"] {
        assert!(!is_kept(name, b"x"), "{name}");
    }
    assert!(!is_kept("notes.txt", b"a = 1\n-----BEGIN RSA PRIVATE KEY-----\n"));
    assert!(is_kept("environment.ts", b"x"));
}
