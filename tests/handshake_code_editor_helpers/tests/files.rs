//! An edit of a language server over several files is done as a whole or not at all, and only in the trusted folder.
use std::fs;
use std::path::Path;

use handshake_code_editor_helper_process::{FolderTrust, NoFolderTrusted};
use handshake_code_editor_workspace_edit::{plan, OpenDocument};
use lsp_types::{Url, WorkspaceEdit};
use serde_json::{json, Value};

struct Trusted;

impl FolderTrust for Trusted {
    fn is_trusted(&self, _folder: &Path) -> bool {
        true
    }
}

fn edit(changes: Value) -> WorkspaceEdit {
    serde_json::from_value(json!({ "documentChanges": changes })).unwrap()
}

fn text(path: &Path, line: u32, from: u32, to: u32, new: &str) -> Value {
    json!({
        "textDocument": { "uri": Url::from_file_path(path).unwrap(), "version": null },
        "edits": [{
            "range": { "start": { "line": line, "character": from }, "end": { "line": line, "character": to } },
            "newText": new,
        }],
    })
}

fn rename(from: &Path, to: &Path) -> Value {
    json!({ "kind": "rename", "oldUri": Url::from_file_path(from).unwrap(), "newUri": Url::from_file_path(to).unwrap() })
}

fn one(kind: &str, path: &Path) -> Value {
    json!({ "kind": kind, "uri": Url::from_file_path(path).unwrap() })
}

#[test]
fn steps_build_on_each_other_and_an_open_text_is_left_to_the_editor() {
    let base = tempfile::tempdir().unwrap();
    let at = |name: &str| base.path().join(name);
    fs::write(at("a.ts"), "\u{feff}let a = 1;\r\nlet b = a;\r\n").unwrap();
    fs::write(at("open.ts"), "old").unwrap();
    let edit = edit(json!([
        rename(&at("a.ts"), &at("new/deep/c.ts")),
        text(&at("new/deep/c.ts"), 0, 4, 5, "c"),
        text(&at("new/deep/c.ts"), 1, 8, 9, "c"),
        one("create", &at("new/d.ts")),
        text(&at("new/d.ts"), 0, 0, 0, "text"),
        rename(&at("open.ts"), &at("Open.ts")),
        text(&at("Open.ts"), 0, 0, 5, "typed!"),
    ]));
    let open_path = at("open.ts");
    let open = [OpenDocument { path: &open_path, text: "typed", unsaved: true }];
    assert!(plan(&edit, base.path(), &NoFolderTrusted, &open).is_err());
    let plan = plan(&edit, base.path(), &Trusted, &open).unwrap();
    assert!(at("a.ts").exists(), "looking changes nothing");
    let applied = plan.apply(&Trusted, &open).unwrap();
    assert_eq!(fs::read(at("new/deep/c.ts")).unwrap(), "\u{feff}let c = 1;\r\nlet b = c;\r\n".as_bytes());
    assert_eq!(fs::read_to_string(at("new/d.ts")).unwrap(), "text");
    assert_eq!(fs::read_to_string(at("Open.ts")).unwrap(), "old");
    let text = &applied.texts[0];
    assert_eq!((&text.path, text.before.as_str(), text.after.as_str()), (&at("open.ts"), "typed", "typed!"));
    assert_eq!(applied.place_of(&at("open.ts")), Some(at("Open.ts")));
    assert_eq!(applied.place_of(&at("a.ts")), Some(at("new/deep/c.ts")));
    applied.undo().unwrap();
    assert_eq!(fs::read(at("a.ts")).unwrap(), "\u{feff}let a = 1;\r\nlet b = a;\r\n".as_bytes());
    assert!(at("open.ts").exists() && !at("new").exists());
}

#[test]
fn what_fails_halfway_is_taken_back() {
    use std::os::windows::fs::OpenOptionsExt;
    let base = tempfile::tempdir().unwrap();
    let at = |name: &str| base.path().join(name);
    fs::write(at("a.ts"), "one").unwrap();
    fs::write(at("b.ts"), "two").unwrap();
    let edit = edit(json!([
        text(&at("a.ts"), 0, 0, 3, "changed"),
        rename(&at("a.ts"), &at("new/a.ts")),
        one("create", &at("new/c.ts")),
        rename(&at("b.ts"), &at("new/b.ts")),
    ]));
    let ready = plan(&edit, base.path(), &Trusted, &[]).unwrap();
    // Another program holds it, and only lets others read.
    let held = fs::OpenOptions::new().read(true).share_mode(1).open(at("b.ts")).unwrap();
    let failure = ready.clone().apply(&Trusted, &[]).unwrap_err();
    drop(held);
    assert!(failure.left.is_empty() && failure.in_the_bin.is_empty(), "{failure:?}");
    assert_eq!(fs::read_to_string(at("a.ts")).unwrap(), "one");
    assert!(!at("new").exists());

    fs::write(at("a.ts"), "ONE").unwrap();
    assert!(ready.apply(&Trusted, &[]).is_err(), "the person saw another text");
    assert_eq!(fs::read_to_string(at("a.ts")).unwrap(), "ONE");
}

#[test]
fn nothing_outside_the_folder_and_nothing_unsaved_is_touched() {
    let base = tempfile::tempdir().unwrap();
    let folder = base.path().join("project");
    let at = |name: &str| folder.join(name);
    fs::create_dir_all(at(".git/hooks")).unwrap();
    fs::create_dir(base.path().join("other")).unwrap();
    for file in ["project/a.ts", "project/b.ts", "other/c.ts"] {
        fs::write(base.path().join(file), "text").unwrap();
    }
    let linked = std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"]).arg(at("link")).arg(base.path().join("other")).output().unwrap();
    assert!(linked.status.success());
    let outside = base.path().join("other/c.ts");
    let refused = [
        text(&outside, 0, 0, 4, ""),
        text(&at("link/c.ts"), 0, 0, 4, ""),
        one("delete", &at("link/c.ts")),
        rename(&at("link/c.ts"), &at("c.ts")),
        rename(&at("a.ts"), &at("link/a.ts")),
        rename(&at("a.ts"), &at("b.ts")),
        one("create", &at("link/new.ts")),
        one("create", &at("a.ts")),
        one("create", &at(".git/hooks/pre-commit")),
        one("delete", &at(".git")),
        one("delete", &folder),
        text(&at("a.ts"), 5, 0, 1, ""),
    ];
    for change in refused {
        let refused = plan(&edit(json!([change])), &folder, &Trusted, &[]);
        assert!(refused.is_err(), "{change}: {refused:?}");
    }
    let path = at("a.ts");
    let open = [OpenDocument { path: &path, text: "typed", unsaved: true }];
    assert!(plan(&edit(json!([one("delete", &path)])), &folder, &Trusted, &open).is_err());
}
