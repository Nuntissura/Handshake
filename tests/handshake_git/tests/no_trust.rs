//! A repository that names a program in every place where Git would start one while it only looks.

use std::{fs, path::{Path, PathBuf}, process::Command};

use handshake_git::{Answer, Change, Control, ErrorKind, Held, Network, Read, Repository, Risk, Side};

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git").arg("-C").arg(root).args(args).output().unwrap();
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
}

fn make(root: &Path) {
    fs::create_dir_all(root).unwrap();
    git(root, &["init", "-q", "-b", "main"]);
    for (name, value) in [("user.name", "Check"), ("user.email", "check@example.invalid"), ("core.autocrlf", "false"), ("commit.gpgsign", "false")] {
        git(root, &["config", name, value]);
    }
}

/// Every program leaves a file with its name in `ran` and passes on what it reads.
fn set_traps(root: &Path, ran: &Path) {
    let ran = ran.to_str().unwrap().replace('\\', "/");
    let trap = |name: &str, then: &str| format!("touch '{ran}/{name}'; {then}");
    for (setting, program) in [
        ("core.fsmonitor", trap("fsmonitor", "exit 1 #")),
        ("core.sshCommand", trap("ssh", "exit 1 #")),
        ("filter.trap.clean", trap("clean", "cat")),
        ("filter.trap.smudge", trap("smudge", "cat")),
        ("filter.trap.required", "true".to_owned()),
        ("filter..clean", trap("unnamed", "cat")),
        ("diff.trap.textconv", trap("textconv", "cat")),
        ("diff.trap.command", trap("command", "true #")),
        ("diff.external", trap("external", "true #")),
        ("gpg.program", trap("gpg", "exit 1 #")),
        ("log.showSignature", "true".to_owned()),
    ] {
        git(root, &["config", setting, &program]);
    }
    let hooks = root.join(".git").join("hooks");
    fs::create_dir_all(&hooks).unwrap();
    for hook in ["post-index-change", "pre-commit", "reference-transaction"] {
        fs::write(hooks.join(hook), format!("#!/bin/sh\ntouch '{ran}/{hook}'\n")).unwrap();
    }
}

fn names(ran: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(ran).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

/// Everything that can be read of a repository. It answers the text of the last commit.
fn read_all(root: &Path, trusted: bool) -> String {
    let mut control = Control::default();
    control.trusted = trusted;
    let repository = Repository::open(root, control).unwrap();
    let file = || "file.txt".to_owned();
    let Ok(Answer::Graph(graph)) = repository.read(&Read::Graph { skip: 0, limit: 10, seen: None, only: vec![] }) else { panic!() };
    let (last, first) = (graph.commits[0].id.clone(), graph.commits[1].id.clone());
    for read in [
        Read::Status,
        Read::State,
        Read::Branches,
        Read::Tags,
        Read::Remotes,
        Read::Stashes,
        Read::Worktrees,
        Read::Submodules,
        Read::FileChange { path: file(), side: Side::Unstaged },
        Read::FileChange { path: file(), side: Side::Staged },
        Read::File { path: file(), at: Held::Staged },
        Read::File { path: file(), at: Held::Before(last.clone()) },
        Read::Commit { id: last.clone() },
        Read::Compare { from: first, to: last.clone() },
        Read::FileHistory { path: file(), skip: 0, limit: 10 },
        Read::LineHistory { path: file(), first: 1, last: 1, limit: 10 },
        Read::Blame { path: file(), commit: None, text: None },
        Read::Blame { path: file(), commit: None, text: Some("typed\n".into()) },
        Read::Conflicts,
        Read::Messages { limit: 10 },
    ] {
        repository.read(&read).unwrap_or_else(|error| panic!("{read:?}: {error}"));
    }
    match repository.read(&Read::File { path: file(), at: Held::LastCommit }).unwrap() {
        Answer::File(file) => file.text,
        other => panic!("{other:?}"),
    }
}

fn place() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let place = tempfile::tempdir().unwrap();
    let (root, ran) = (place.path().join("one"), place.path().join("ran"));
    fs::create_dir(&ran).unwrap();
    make(&root);
    fs::write(root.join(".gitattributes"), "file.txt filter=trap diff=trap\nother.txt filter=\n").unwrap();
    fs::write(root.join("other.txt"), "x\n").unwrap();
    for text in ["a\n", "b\n"] {
        fs::write(root.join("file.txt"), text).unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", text.trim()]);
    }
    // A submodule with a filter of its own.
    let inner = root.join("inner");
    make(&inner);
    fs::write(inner.join(".gitattributes"), "* filter=inner\n").unwrap();
    fs::write(inner.join("deep.txt"), "x\n").unwrap();
    git(&inner, &["add", "."]);
    git(&inner, &["commit", "-q", "-m", "inner"]);
    git(&root, &["add", "inner"]);
    git(&root, &["commit", "-q", "-m", "last"]);
    let program = format!("touch '{}/inner'; cat", ran.to_str().unwrap().replace('\\', "/"));
    git(&inner, &["config", "filter.inner.clean", &program]);

    set_traps(&root, &ran);
    // Same length as before, so that Git has to read them.
    fs::write(root.join("file.txt"), "c\n").unwrap();
    fs::write(root.join("other.txt"), "y\n").unwrap();
    fs::write(inner.join("deep.txt"), "y\n").unwrap();
    (place, root, ran)
}

#[test]
fn looking_starts_nothing_in_a_folder_without_trust() {
    let (_place, root, ran) = place();
    assert_eq!(read_all(&root, false), "b\n");
    assert_eq!(names(&ran), Vec::<String>::new());

    // The traps do work: the same reading of a trusted folder runs what the person set up.
    assert_eq!(read_all(&root, true), "b\n");
    let ran = names(&ran);
    for name in ["clean", "fsmonitor", "inner", "smudge"] {
        assert!(ran.contains(&name.to_owned()), "{name} did not run, only {ran:?}");
    }
    // A comparison never shows what another program makes of the lines.
    for name in ["command", "external", "textconv", "gpg"] {
        assert!(!ran.contains(&name.to_owned()), "{name} ran");
    }
}

#[test]
fn nothing_changes_in_a_folder_without_trust() {
    let (_place, root, ran) = place();
    let repository = Repository::open(&root, Control::default()).unwrap();
    let discard = Risk::Discard { paths: vec!["file.txt".into()] };
    let refusals = [
        repository.change(&Change::Stage { paths: vec!["file.txt".into()] }).unwrap_err(),
        repository.network(&Network::Fetch { remote: None, prune: false, unattended: true }).unwrap_err(),
        repository.prepare(&discard).unwrap_err(),
        repository.perform(&discard, &handshake_git::Confirmed::by_person("person", "seen")).unwrap_err(),
    ];
    assert!(refusals.iter().all(|refusal| refusal.kind == ErrorKind::NotTrusted));
    assert_eq!(names(&ran), Vec::<String>::new());

    // A name that Git would read wrongly when it is switched off.
    git(&root, &["config", "filter.a=b.clean", "exit 1"]);
    assert_eq!(Repository::open(&root, Control::default()).err().unwrap().kind, ErrorKind::NotTrusted);
}

#[test]
fn places_name_every_folder_that_is_read() {
    let place = tempfile::tempdir().unwrap();
    let (one, two) = (place.path().join("one"), place.path().join("two"));
    make(&one);
    make(&two);
    let objects = one.join(".git").join("objects");
    fs::write(two.join(".git").join("objects").join("info").join("alternates"), format!("{}\n", objects.to_str().unwrap())).unwrap();
    let places = Repository::open(&two, Control::default()).unwrap().places().unwrap();
    assert!(places.iter().any(|place| *place == objects));

    // Only a file that points to the history of another folder.
    let three = place.path().join("three");
    fs::create_dir(&three).unwrap();
    fs::write(three.join(".git"), format!("gitdir: {}\n", one.join(".git").to_str().unwrap())).unwrap();
    let places = Repository::open(&three, Control::default()).unwrap().places().unwrap();
    assert!(places.iter().any(|place| place.ends_with("one/.git")));
}
