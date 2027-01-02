//! Real repositories in a temporary folder, made for each check.

use std::{fs, path::{Path, PathBuf}, process::Command};

use handshake_git::{
    clone_repository, lines::Selection, Answer, Change, Confirmed, Control, ErrorKind, FileChange, MergeSide, Network,
    Read, Repository, Risk, Side,
};

/// As for a folder that the person trusts.
fn trusted() -> Control {
    let mut control = Control::default();
    control.trusted = true;
    control
}

struct Place {
    folder: tempfile::TempDir,
}

impl Place {
    fn new() -> Self {
        Self { folder: tempfile::tempdir().unwrap() }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.folder.path().join(name)
    }

    /// A repository with one commit of `file.txt`.
    fn repository(&self, name: &str, text: &str) -> Repository {
        let root = self.path(name);
        fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        set_person(&root);
        fs::write(root.join("file.txt"), text).unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "first"]);
        Repository::open(&root, trusted()).unwrap()
    }
}

fn set_person(root: &Path) {
    for (name, value) in [("user.name", "Check"), ("user.email", "check@example.invalid"), ("core.autocrlf", "false"), ("commit.gpgsign", "false")] {
        git(root, &["config", name, value]);
    }
}

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git").arg("-C").arg(root).args(args).output().unwrap();
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap()
}

fn commit(root: &Path, text: &str, message: &str) {
    fs::write(root.join("file.txt"), text).unwrap();
    git(root, &["commit", "-q", "-am", message]);
}

fn lines(removed: &[u32], added: &[u32]) -> Selection {
    Selection { removed: removed.iter().copied().collect(), added: added.iter().copied().collect() }
}

fn file_change(repository: &Repository, side: Side) -> FileChange {
    match repository.read(&Read::FileChange { path: "file.txt".into(), side }).unwrap() {
        Answer::FileChange(change) => change,
        other => panic!("{other:?}"),
    }
}

fn yes(seen: &str) -> Confirmed {
    Confirmed::by_person("account-of-a-person", seen)
}

#[test]
fn only_the_chosen_lines_move() {
    let place = Place::new();
    let repository = place.repository("one", "a\nb\nc\nd\n");
    let root = repository.root().to_path_buf();
    git(&root, &["config", "core.autocrlf", "true"]);
    let file = root.join("file.txt");
    // Two replaced lines, a new last one without a line end, and line ends of Windows.
    fs::write(&file, "a\r\nB\r\nC\r\nd\r\ne").unwrap();

    let seen = file_change(&repository, Side::Unstaged);
    let (path, base, new) = (seen.path.clone(), seen.base.clone(), seen.new.clone());
    let chosen = lines(&[3], &[3]);
    repository.change(&Change::StageLines { path: path.clone(), base: base.clone(), new: new.clone(), lines: chosen.clone() }).unwrap();
    assert_eq!(git(&root, &["show", ":file.txt"]), "a\nb\nC\nd\n");
    assert_eq!(fs::read(&file).unwrap(), b"a\r\nB\r\nC\r\nd\r\ne");

    // The choice was made in a text that is no longer there.
    let again = repository.change(&Change::StageLines { path: path.clone(), base, new, lines: chosen });
    assert_eq!(again.unwrap_err().kind, ErrorKind::Changed);

    let staged = file_change(&repository, Side::Staged);
    let all = staged.hunks[0].selection();
    repository.change(&Change::UnstageLines { path: path.clone(), base: staged.base, new: staged.new, lines: all }).unwrap();
    assert_eq!(git(&root, &["show", ":file.txt"]), "a\nb\nc\nd\n");

    let seen = file_change(&repository, Side::Unstaged);
    let risk = Risk::DiscardLines { path, base: seen.base, new: seen.new, lines: lines(&[2], &[2]) };
    let loss = repository.prepare(&risk).unwrap();
    assert_eq!(loss.lost[0].what, "B");
    repository.perform(&risk, &yes(&loss.seen)).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"a\r\nb\r\nC\r\nd\r\ne");
}

#[test]
fn a_risk_needs_the_yes_to_exactly_this_loss() {
    let place = Place::new();
    let repository = place.repository("one", "a\n");
    let root = repository.root().to_path_buf();
    let file = root.join("file.txt");

    fs::write(&file, "changed\n").unwrap();
    let discard = Risk::Discard { paths: vec!["file.txt".into()] };
    let loss = repository.prepare(&discard).unwrap();
    assert_eq!(repository.perform(&discard, &Confirmed::by_person("", &loss.seen)).unwrap_err().kind, ErrorKind::Refused);
    assert_eq!(repository.perform(&discard, &yes("something else")).unwrap_err().kind, ErrorKind::Changed);
    fs::write(&file, "more work\n").unwrap();
    assert_eq!(repository.perform(&discard, &yes(&loss.seen)).unwrap_err().kind, ErrorKind::Changed);
    assert_eq!(fs::read_to_string(&file).unwrap(), "more work\n");
    let loss = repository.prepare(&discard).unwrap();
    repository.perform(&discard, &yes(&loss.seen)).unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "a\n");

    git(&root, &["switch", "-q", "-c", "work"]);
    commit(&root, "b\n", "only on work");
    let tip = git(&root, &["rev-parse", "HEAD"]).trim().to_owned();
    git(&root, &["switch", "-q", "main"]);
    let delete = Risk::DeleteBranch { name: "work".into() };
    let loss = repository.prepare(&delete).unwrap();
    assert_eq!(loss.total, 1);
    assert!(loss.lost[0].name.ends_with("only on work"));
    // The yes to one action is no yes to another.
    assert_eq!(repository.perform(&Risk::DeleteTag { name: "work".into() }, &yes(&loss.seen)).unwrap_err().kind, ErrorKind::Invalid);
    let done = repository.perform(&delete, &yes(&loss.seen)).unwrap();
    assert_eq!(done.still_at, Some(tip));
}

#[test]
fn nothing_overwrites_or_rewrites_what_others_have() {
    let place = Place::new();
    let mine = place.repository("mine", "a\n");
    let root = mine.root().to_path_buf();
    git(place.folder.path(), &["init", "-q", "--bare", "-b", "main", "there.git"]);
    let there = place.path("there.git");
    mine.change(&Change::AddRemote { name: "origin".into(), url: there.to_str().unwrap().into() }).unwrap();
    mine.network(&Network::Push { branch: "main".into(), remote: Some("origin".into()) }).unwrap();

    for change in [Change::UndoLastCommit, Change::Amend { message: Some("other".into()) }] {
        assert_eq!(mine.change(&change).unwrap_err().kind, ErrorKind::Refused);
    }

    let other = clone_repository(there.to_str().unwrap(), place.folder.path(), "other", false, &trusted()).unwrap();
    set_person(&other);
    commit(&other, "theirs\n", "theirs");
    git(&other, &["push", "-q"]);
    let theirs = git(&other, &["rev-parse", "HEAD"]);
    commit(&root, "mine\n", "mine");
    git(&root, &["config", "push.default", "matching"]);
    let push = Network::Push { branch: "main".into(), remote: None };
    assert_eq!(mine.network(&push).unwrap_err().kind, ErrorKind::Refused);
    assert_eq!(git(&there, &["rev-parse", "main"]), theirs);

    // A branch on the remote that moved after the question stays.
    git(&other, &["push", "-q", "origin", "HEAD:refs/heads/work"]);
    let delete = Risk::DeleteRemoteBranch { remote: "origin".into(), name: "work".into() };
    let loss = mine.prepare(&delete).unwrap();
    commit(&other, "later\n", "later");
    git(&other, &["push", "-q", "origin", "HEAD:refs/heads/work"]);
    assert_eq!(mine.perform(&delete, &yes(&loss.seen)).unwrap_err().kind, ErrorKind::Changed);
    git(&there, &["rev-parse", "--verify", "work"]);
}

#[test]
fn a_merged_text_does_not_replace_later_work() {
    let place = Place::new();
    let repository = place.repository("one", "a\n");
    let root = repository.root().to_path_buf();
    git(&root, &["switch", "-q", "-c", "work"]);
    commit(&root, "theirs\n", "theirs");
    git(&root, &["switch", "-q", "main"]);
    commit(&root, "ours\n", "ours");
    let done = repository.change(&Change::Merge { from: "work".into(), how: handshake_git::MergeHow::Normal }).unwrap();
    assert_eq!(done.conflicts, ["file.txt"]);
    let Answer::Conflict(conflict) = repository.read(&Read::Conflict { path: "file.txt".into() }).unwrap() else { panic!() };
    assert_eq!((conflict.current.text.as_str(), conflict.incoming.text.as_str()), ("ours\n", "theirs\n"));
    fs::write(root.join("file.txt"), "solved by hand\n").unwrap();
    let resolve = Change::Resolve { path: "file.txt".into(), text: "ours\n".into(), seen: conflict.seen };
    assert_eq!(repository.change(&resolve).unwrap_err().kind, ErrorKind::Changed);
    assert_eq!(fs::read_to_string(root.join("file.txt")).unwrap(), "solved by hand\n");

    let side = Risk::TakeSide { path: "file.txt".into(), side: MergeSide::Incoming };
    let loss = repository.prepare(&side).unwrap();
    repository.perform(&side, &yes(&loss.seen)).unwrap();
    repository.change(&Change::Continue).unwrap();
    assert_eq!(git(&root, &["show", "HEAD:file.txt"]), "theirs\n");
}

#[test]
fn removing_a_worktree_names_all_files_and_stops_at_a_link() {
    let place = Place::new();
    let repository = place.repository("one", "a\n");
    let tree = place.path("tree");
    let add = Change::AddWorktree { path: tree.clone(), branch: "work".into(), new_from: Some("main".into()) };
    repository.change(&add).unwrap();
    fs::write(tree.join(".gitignore"), "left-out\n").unwrap();
    fs::write(tree.join("left-out"), "not in Git\n").unwrap();
    let remove = Risk::RemoveWorktree { path: tree.clone() };
    let names: Vec<String> = repository.prepare(&remove).unwrap().lost.into_iter().map(|lost| lost.name).collect();
    assert!(names.contains(&"left-out".to_owned()) && names.contains(&".gitignore".to_owned()), "{names:?}");

    let elsewhere = place.path("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    fs::write(elsewhere.join("keep"), "keep").unwrap();
    let link = tree.join("link");
    #[cfg(windows)]
    assert!(Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&link).arg(&elsewhere).output().unwrap().status.success());
    #[cfg(unix)]
    std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
    assert_eq!(repository.prepare(&remove).unwrap_err().kind, ErrorKind::Refused);
    #[cfg(windows)]
    fs::remove_dir(&link).unwrap();
    #[cfg(unix)]
    fs::remove_file(&link).unwrap();
    let loss = repository.prepare(&remove).unwrap();
    repository.perform(&remove, &yes(&loss.seen)).unwrap();
    assert!(!tree.exists() && elsewhere.join("keep").exists());
}

#[test]
fn sign_in_details_are_refused_and_never_shown() {
    let place = Place::new();
    let repository = place.repository("one", "a\n");
    let url = "https://someone:hidden-word@example.invalid/team/project.git";
    let add = Change::AddRemote { name: "origin".into(), url: url.into() };
    assert_eq!(repository.change(&add).unwrap_err().kind, ErrorKind::Invalid);
    // Put there by somebody else.
    git(repository.root(), &["remote", "add", "origin", url]);
    let shown = format!("{:?}", repository.read(&Read::Remotes).unwrap());
    let loss = format!("{:?}", repository.prepare(&Risk::RemoveRemote { name: "origin".into() }).unwrap());
    let failed = repository.network(&Network::Fetch { remote: None, prune: false, unattended: true }).unwrap_err();
    for text in [shown, loss, format!("{failed:?}")] {
        assert!(!text.contains("hidden-word") && !text.contains("someone"), "{text}");
    }
}
