use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use handshake_code_editor_folder_search::{FolderSearch, Outcome, Query, Replacement, Scope};

fn finish(search: &mut FolderSearch) {
    let end = Instant::now() + Duration::from_secs(20);
    while search.busy() {
        search.poll();
        assert!(Instant::now() < end, "the work does not end");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(search.take_error(), None);
}

fn find(root: &Path, text: &str, is_regex: bool) -> FolderSearch {
    let mut search = FolderSearch::new(Arc::new(|| {}));
    let scope = Scope { root: root.to_owned(), ..Scope::default() };
    search.search(&scope, &Query { text: text.to_owned(), is_regex, ..Query::default() }).unwrap();
    finish(&mut search);
    search
}

fn plan(search: &mut FolderSearch, text: &str) {
    search.plan(Replacement { text: text.to_owned(), keep_case: false });
    finish(search);
}

fn names(search: &FolderSearch) -> Vec<&str> {
    search.found().iter().map(|file| file.name.as_str()).collect()
}

fn outcome(search: &mut FolderSearch) -> Outcome {
    finish(search);
    search.take_outcome().unwrap()
}

#[test]
fn a_replacement_writes_only_what_was_searched_and_can_be_put_back() {
    let folder = tempfile::tempdir().unwrap();
    let file = |name: &str| folder.path().join(name);
    fs::create_dir(file("out")).unwrap();
    let marked = b"\xEF\xBB\xBFthe Cat\r\ncat\nno\xC3\xA9 cat";
    for (name, bytes) in [
        (".gitignore", &b"out/\n"[..]),
        ("a.txt", marked),
        ("changed.txt", b"cat\n"),
        ("open.txt", b"cat\n"),
        ("out/ignored.txt", b"cat\n"),
        ("picture.bin", b"cat\0"),
    ] {
        fs::write(file(name), bytes).unwrap();
    }

    let mut search = find(folder.path(), "cat", false);
    assert_eq!(names(&search), ["a.txt", "changed.txt", "open.txt"]);
    search.tick(0, Some(1), false);
    plan(&mut search, "bird");
    assert_eq!(search.changes().unwrap().len(), 3);
    assert_eq!(fs::read(file("a.txt")).unwrap(), marked, "a plan writes nothing");

    fs::write(file("changed.txt"), "cat, edited\n").unwrap();
    assert!(search.replace(None, Arc::new(|path: &Path| path.ends_with("open.txt"))));
    let done = outcome(&mut search);
    assert_eq!((done.places, done.files.len(), done.left.len()), (2, 1, 2));
    assert_eq!(fs::read(file("a.txt")).unwrap(), b"\xEF\xBB\xBFthe bird\r\ncat\nno\xC3\xA9 bird");
    assert_eq!(fs::read(file("changed.txt")).unwrap(), b"cat, edited\n");
    assert_eq!(fs::read(file("open.txt")).unwrap(), b"cat\n");

    assert!(search.undo(Arc::new(|_: &Path| true)));
    assert_eq!(outcome(&mut search).files.len(), 0);
    assert!(search.can_undo(), "unsaved text in a tab keeps the way back");
    assert!(search.undo(Arc::new(|_: &Path| false)));
    assert_eq!(outcome(&mut search).files.len(), 1);
    assert_eq!(fs::read(file("a.txt")).unwrap(), marked);
    assert!(!search.can_undo());
}

#[test]
fn putting_back_keeps_a_later_edit() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("a.txt");
    fs::write(&file, "one\n").unwrap();
    let mut search = find(folder.path(), "one", false);
    plan(&mut search, "two");
    search.replace(None, Arc::new(|_: &Path| false));
    finish(&mut search);
    fs::write(&file, "two, edited\n").unwrap();
    search.undo(Arc::new(|_: &Path| false));
    assert_eq!(outcome(&mut search).left.len(), 1);
    assert_eq!(fs::read(&file).unwrap(), b"two, edited\n");
    assert!(!search.can_undo(), "an edited file has no way back");
}

#[test]
fn an_expression_replaces_groups_and_line_breaks() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("a.txt");
    fs::write(&file, "let a = 1;\r\nlet b = 2;\r\n").unwrap();
    let mut search = find(folder.path(), r"(\w) = (\d);\n", true);
    assert_eq!(search.found()[0].places.len(), 2);
    plan(&mut search, r"\u$1 = $2$$;\n\n");
    search.replace(None, Arc::new(|_: &Path| false));
    finish(&mut search);
    assert_eq!(fs::read(&file).unwrap(), b"let A = 1$;\r\n\r\nlet B = 2$;\r\n\r\n");
}

#[test]
fn edits_in_the_text_of_the_results_reach_only_their_lines() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("a.txt");
    fs::write(&file, "one\r\ncat\r\n\r\nfour\r\ncat").unwrap();
    let mut search = find(folder.path(), "cat", false);
    assert!(search.write_text(1));
    finish(&mut search);
    let results = search.take_text().unwrap();
    let text = results.text();
    assert!(text.ends_with("\na.txt:\n  1  one\n  2: cat\n  3  \n  4  four\n  5: cat\n"), "{text}");

    search.plan_text(&results, &text).unwrap();
    assert!(search.changes().unwrap().is_empty(), "the same text changes nothing");
    assert!(search.plan_text(&results, &text.replace("four", "fo\nur")).is_err());
    assert!(search.changes().is_none());
    let edited = text.replace("  2: cat", "  2: a bird").replace("  3  \n", "  3\n").replace("  4  four\n", "");
    search.plan_text(&results, &edited).unwrap();
    search.replace(None, Arc::new(|_: &Path| false));
    finish(&mut search);
    assert_eq!(fs::read(&file).unwrap(), b"one\r\na bird\r\n\r\nfour\r\ncat");
}

#[test]
fn a_file_keeps_its_encoding() {
    let folder = tempfile::tempdir().unwrap();
    let file = |name: &str| folder.path().join(name);
    let wide = |text: &str| text.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>();
    let marked = [&[0xFF, 0xFE][..], &wide("caf\u{e9} cat\n")].concat();
    fs::write(file("latin.txt"), b"caf\xE9 cat\n").unwrap();
    fs::write(file("marked.txt"), &marked).unwrap();
    fs::write(file("plain.txt"), wide("a cat\n")).unwrap();
    let mut search = find(folder.path(), "cat", false);
    assert_eq!(names(&search), ["latin.txt", "marked.txt", "plain.txt"]);

    plan(&mut search, "\u{4e2d}");
    search.replace(None, Arc::new(|_: &Path| false));
    let done = outcome(&mut search);
    assert_eq!((done.files.len(), done.left.len()), (2, 1), "Windows-1252 does not have this letter");
    assert_eq!(fs::read(file("latin.txt")).unwrap(), b"caf\xE9 cat\n");
    assert_eq!(fs::read(file("marked.txt")).unwrap(), [&[0xFF, 0xFE][..], &wide("caf\u{e9} \u{4e2d}\n")].concat());
    search.undo(Arc::new(|_: &Path| false));
    finish(&mut search);
    assert_eq!(fs::read(file("marked.txt")).unwrap(), marked);

    let mut search = find(folder.path(), "cat", false);
    plan(&mut search, "\u{fc}");
    search.replace(None, Arc::new(|_: &Path| false));
    finish(&mut search);
    assert_eq!(fs::read(file("latin.txt")).unwrap(), b"caf\xE9 \xFC\n");
}
