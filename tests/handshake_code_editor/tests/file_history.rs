//! Earlier versions of files: putting back loses nothing, and the limits and the left out files hold.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use handshake_code_editor_file_history::{FileKey, History, Kept, Limits, Rules, Store, Version, Why};

#[derive(Default)]
struct Memory(Mutex<BTreeMap<String, (Version, Vec<u8>)>>);

impl Store for Memory {
    fn versions(&self, file: &FileKey) -> Result<Vec<Version>, String> {
        Ok(self.all()?.into_iter().filter(|version| version.file == *file).collect())
    }
    fn all(&self) -> Result<Vec<Version>, String> {
        Ok(self.0.lock().unwrap().values().map(|(version, _)| version.clone()).collect())
    }
    fn size(&self) -> Result<u64, String> {
        Ok(self.0.lock().unwrap().values().map(|(_, bytes)| bytes.len() as u64).sum())
    }
    fn content(&self, id: &str) -> Result<Vec<u8>, String> {
        self.0.lock().unwrap().get(id).map(|(_, bytes)| bytes.clone()).ok_or_else(|| "missing".to_owned())
    }
    fn keep(&self, version: &Version, content: &[u8]) -> Result<(), String> {
        self.0.lock().unwrap().insert(version.id.clone(), (version.clone(), content.to_vec()));
        Ok(())
    }
    fn forget(&self, ids: &[String]) -> Result<(), String> {
        self.0.lock().unwrap().retain(|id, _| !ids.contains(id));
        Ok(())
    }
    fn moved(&self, from: &FileKey, to: &FileKey) -> Result<(), String> {
        for (version, _) in self.0.lock().unwrap().values_mut().filter(|(version, _)| version.file == *from) {
            version.file = to.clone();
        }
        Ok(())
    }
}

fn history(limits: Limits) -> History {
    History::new(Arc::new(Memory::default()), Rules::new(limits, "*.log").unwrap())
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
    history.before_save(&file, &path, 0).unwrap();
    std::fs::write(&path, "second").unwrap();
    history.saved(&file, b"second", 0).unwrap();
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
    history.saved(&file, b"small", 0).unwrap();
    std::fs::write(&path, "much more than ten bytes").unwrap();
    let small = history.versions(&file).unwrap().pop().unwrap();
    assert!(history.put_back(&small, &path, MINUTE).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "much more than ten bytes");
}

#[test]
fn limits_take_the_oldest_and_never_the_newest() {
    let file = key("a.txt");
    let history = history(Limits { per_file: 3, days: Some(1), all_bytes: 12, ..Limits::default() });
    for (at, text) in ["one", "two", "three", "four"].iter().enumerate() {
        history.saved(&file, text.as_bytes(), at as i64 * MINUTE).unwrap();
    }
    assert_eq!(contents(&history, &file), ["four", "three", "two"]);
    // Saves right after each other are one version.
    history.saved(&file, b"five", 3 * MINUTE + 5000).unwrap();
    assert_eq!(contents(&history, &file), ["five", "three", "two"]);
    // Too much in all: the oldest go, also when one version alone is too much.
    history.saved(&file, b"a text that is too long", 9 * MINUTE).unwrap();
    assert_eq!(contents(&history, &file), ["a text that is too long"]);
    history.clean(3 * 24 * 60 * MINUTE).unwrap();
    assert!(contents(&history, &file).is_empty());
}

#[test]
fn secrets_and_left_out_files_are_not_kept() {
    let history = history(Limits::default());
    for name in [".env", "app/.env.local", "keys/server.pem", "home/.ssh/config", "secrets/db.txt", "debug.log"] {
        assert!(matches!(history.saved(&key(name), b"x", 0).unwrap(), Kept::No(_)), "{name}");
    }
    let key_text = b"a = 1\n-----BEGIN RSA PRIVATE KEY-----\n";
    assert!(matches!(history.saved(&key("notes.txt"), key_text, 0).unwrap(), Kept::No(_)));
    assert!(matches!(history.saved(&key("environment.ts"), b"x", 0).unwrap(), Kept::Yes(_)));
}
