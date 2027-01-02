//! Actions that can lose work: first what would be lost, then the action with a person's confirmation.

use std::{collections::HashMap, fs, path::Path};

use sha2::{Digest, Sha256};

use crate::{
    names,
    repository::{changed_in, Changed},
    run::{without_sign_in, READING},
    worktrees::{folder_link_in, same_folder},
    Done, Error, ErrorKind, Loss, LostItem, MergeSide, Operation, Repository, Risk, Worktree,
};

/// How many lost items are named. The total is always right.
const SHOWN: usize = 200;

/// The yes of a person to one [`Loss`].
///
/// Make it only from the login of a person. A model, a script or a header in a request cannot confirm.
#[derive(Debug, Clone)]
pub struct Confirmed {
    person: String,
    seen: String,
}

impl Confirmed {
    /// `person` is the account that is logged in, `seen` the value of the loss that was shown.
    pub fn by_person(person: impl Into<String>, seen: impl Into<String>) -> Self {
        Self { person: person.into(), seen: seen.into() }
    }

    pub fn person(&self) -> &str {
        &self.person
    }
}

/// What an examination finds. `facts` changes whenever the loss does.
#[derive(Default)]
struct Found {
    question: String,
    lost: Vec<LostItem>,
    notes: Vec<String>,
    facts: String,
}

fn item(name: impl Into<String>, what: impl Into<String>) -> LostItem {
    LostItem { name: name.into(), what: what.into() }
}

fn commits(lines: Vec<String>) -> Vec<LostItem> {
    lines.into_iter().map(|line| item(line, "commit that is on no other branch or tag")).collect()
}

fn invalid(reason: impl Into<String>) -> Error {
    Error::new(ErrorKind::Invalid, reason)
}

fn refused(reason: impl Into<String>) -> Error {
    Error::new(ErrorKind::Refused, reason)
}

/// Size and time of a file, which change when somebody writes to it.
fn stamp(file: &Path) -> String {
    fs::symlink_metadata(file).map_or("absent".to_owned(), |facts| {
        format!("{} {:?}", facts.len(), facts.modified().ok())
    })
}

fn say_changed(file: &Changed) -> &'static str {
    match (file.index, file.folder) {
        ('!', _) => "file that Git leaves out",
        ('?', _) => "new file",
        ('D', _) | (_, 'D') => "deletion",
        _ => "changes that are not committed",
    }
}

/// The files that discarding would touch.
struct ToDiscard {
    /// They get their staged or committed text back.
    back: Vec<String>,
    /// They go to the Recycle Bin.
    new: Vec<String>,
    /// Announced to Git without text.
    announced: Vec<String>,
    /// Repositories of their own, which stay.
    repositories: Vec<String>,
}

impl Repository {
    /// What `risk` would lose now. Nothing changes.
    pub fn prepare(&self, risk: &Risk) -> Result<Loss, Error> {
        self.needs_trust()?;
        let found = self.examine(risk)?;
        let mut all = Sha256::new();
        for part in [&self.root.to_string_lossy(), format!("{risk:?}").as_str(), &found.facts] {
            all.update(part.len().to_le_bytes());
            all.update(part);
        }
        for lost in &found.lost {
            all.update(format!("{lost:?}"));
        }
        let total = found.lost.len();
        let mut lost = found.lost;
        lost.truncate(SHOWN);
        Ok(Loss {
            risk: risk.clone(),
            question: found.question,
            lost,
            total,
            notes: found.notes,
            seen: format!("{:x}", all.finalize()),
        })
    }

    /// Do it, if it still loses exactly what the person saw.
    pub fn perform(&self, risk: &Risk, confirmed: &Confirmed) -> Result<Done, Error> {
        self.needs_trust()?;
        if confirmed.person.trim().is_empty() || confirmed.seen.is_empty() {
            return Err(refused("A person has to confirm this."));
        }
        let turn = self.turn();
        // What happens on a remote does not hold up the work here.
        let on_remote = matches!(risk, Risk::DeleteRemoteBranch { .. } | Risk::DeleteRemoteTag { .. });
        let _turn = (!on_remote).then(|| turn.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
        if self.prepare(risk)?.seen != confirmed.seen {
            return Err(Error::new(ErrorKind::Changed, "Something changed since you were asked. Look at it again."));
        }
        self.do_it(risk)
    }

    fn examine(&self, risk: &Risk) -> Result<Found, Error> {
        match risk {
            Risk::Discard { paths } => self.examine_discard(paths),
            Risk::DiscardLines { path, base, new, lines } => {
                let gone = self.lines_to_discard(path, base, new, lines)?;
                let mut notes = Vec::new();
                if !lines.removed.is_empty() {
                    notes.push(format!("{} removed lines come back.", lines.removed.len()));
                }
                Ok(Found {
                    question: format!("Undo the chosen lines of {path}? This cannot be undone."),
                    lost: gone.into_iter().map(|(line, text)| item(format!("line {line}"), text)).collect(),
                    notes,
                    facts: String::new(),
                })
            }
            Risk::RestoreFile { path, commit } => self.examine_restore(path, commit),
            Risk::DeleteBranch { name } => {
                let name = names::plain("branch", name)?;
                let full = format!("refs/heads/{name}");
                let branches = self.branches()?;
                let branch = branches.iter().find(|branch| !branch.remote && branch.name == name);
                let branch = branch.ok_or_else(|| invalid(format!("There is no branch {name}.")))?;
                if branch.current || branch.worktree.is_some() {
                    return Err(refused(format!("The branch {name} is checked out. Switch to another one first.")));
                }
                Ok(Found {
                    question: format!("Delete the branch {name}?"),
                    lost: commits(self.only_at(&full)?),
                    notes: vec![format!("Until Git cleans up, its last commit can still be opened as {}.", branch.commit)],
                    facts: branch.commit.clone(),
                })
            }
            Risk::DeleteRemoteBranch { remote, name } => {
                let (remote, name) = (self.known_remote(remote)?, names::plain("branch", name)?);
                let tip = self.there_now(&remote, &format!("refs/heads/{name}"))?;
                let known = self.git(READING, &["cat-file", "-e", &format!("{tip}^{{commit}}")])?.worked();
                let lost = if known {
                    commits(self.only_from(&tip, &format!("refs/remotes/{remote}/{name}"))?)
                } else {
                    vec![item(tip.clone(), "commits on the remote that were never fetched here")]
                };
                Ok(Found {
                    question: format!("Delete the branch {name} on {remote}, for everybody?"),
                    lost,
                    notes: Vec::new(),
                    facts: tip,
                })
            }
            Risk::DeleteTag { name } => {
                let name = names::plain("tag", name)?;
                let full = format!("refs/tags/{name}");
                let id = self.ask_line(&["rev-parse", "--verify", "--quiet", &full])?;
                let id = id.ok_or_else(|| invalid(format!("There is no tag {name}.")))?;
                Ok(Found {
                    question: format!("Delete the tag {name}?"),
                    lost: commits(self.only_at(&full)?),
                    notes: vec!["The tag stays on remotes where it was pushed.".to_owned()],
                    facts: id,
                })
            }
            Risk::DeleteRemoteTag { remote, name } => {
                let (remote, name) = (self.known_remote(remote)?, names::plain("tag", name)?);
                Ok(Found {
                    question: format!("Delete the tag {name} on {remote}, for everybody?"),
                    lost: vec![item(name, "tag on the remote")],
                    notes: Vec::new(),
                    facts: self.there_now(&remote, &format!("refs/tags/{name}"))?,
                })
            }
            Risk::DropStash { id } => {
                let stashes = self.stashes()?;
                let stash = stashes.iter().find(|stash| stash.id == *id);
                let stash = stash.ok_or_else(|| Error::new(ErrorKind::Changed, "This stash no longer exists."))?;
                let files = self.ask_text(&["stash", "show", "--include-untracked", "--name-only", "-z", id])?;
                Ok(Found {
                    question: format!("Delete the stash \"{}\"?", stash.message),
                    lost: files.split('\0').filter(|file| !file.is_empty()).map(|file| item(file, "stashed changes")).collect(),
                    notes: vec![format!("Until Git cleans up, it can still be opened as {id}.")],
                    facts: String::new(),
                })
            }
            Risk::ClearStashes => {
                let stashes = self.stashes()?;
                if stashes.is_empty() {
                    return Err(invalid("There are no stashes."));
                }
                Ok(Found {
                    question: "Delete all stashes?".to_owned(),
                    facts: stashes.iter().map(|stash| stash.id.as_str()).collect(),
                    lost: stashes.into_iter().map(|stash| item(stash.message, "stash")).collect(),
                    notes: Vec::new(),
                })
            }
            Risk::RemoveRemote { name } => {
                let name = self.known_remote(name)?;
                let start = format!("{name}/");
                let branches = self.branches()?;
                let here = branches.into_iter().filter(|branch| branch.remote && branch.name.starts_with(&start));
                let address = self.ask_line(&["remote", "get-url", "--", &name])?.unwrap_or_default();
                Ok(Found {
                    question: format!("Remove the remote {name} ({})?", without_sign_in(&address)),
                    lost: here.map(|branch| item(branch.name, "what was fetched of this branch")).collect(),
                    notes: vec!["Nothing changes on the remote itself.".to_owned()],
                    facts: address,
                })
            }
            Risk::RemoveWorktree { path } => self.examine_worktree(path),
            Risk::Abort => {
                let operation = self.operation().ok_or_else(|| invalid("There is nothing to stop."))?;
                let what = match operation {
                    Operation::Merge => "merge",
                    Operation::Rebase => "rebase",
                    Operation::CherryPick => "cherry-pick",
                    Operation::Revert => "revert",
                };
                self.examine_step(format!("Stop the {what} and go back to before it?"))
            }
            Risk::SkipRebaseStep => {
                if self.operation() != Some(Operation::Rebase) {
                    return Err(invalid("No rebase is in progress."));
                }
                let commit = self.ask_line(&["log", "--no-walk", "--format=%h %s", "REBASE_HEAD"])?.unwrap_or_default();
                let mut found = self.examine_step(format!("Leave out the commit {commit}?"))?;
                found.lost.insert(0, item(commit, "commit that is left out of the branch"));
                Ok(found)
            }
            Risk::TakeSide { path, side } => {
                let path = self.check_in_conflict(path)?;
                let (taken, other, stage) = match side {
                    MergeSide::Current => ("current", "incoming", 2),
                    MergeSide::Incoming => ("incoming", "current", 3),
                };
                let mut notes = Vec::new();
                if !self.has_side(&path, stage)? {
                    notes.push(format!("The {taken} side deleted the file, so it goes away."));
                }
                Ok(Found {
                    question: format!("Take the whole {taken} side of {path}?"),
                    lost: vec![item(&path, format!("the {other} changes, and what was already resolved by hand in this file"))],
                    notes,
                    facts: stamp(&self.root.join(&path)),
                })
            }
        }
    }

    fn to_discard(&self, paths: &[String]) -> Result<ToDiscard, Error> {
        let wanted = names::all_inside(paths)?;
        let under = |path: &str| {
            wanted.iter().any(|wanted| path.strip_prefix(wanted.as_str()).is_some_and(|rest| rest.is_empty() || rest.starts_with('/')))
        };
        let mut found =
            ToDiscard { back: Vec::new(), new: Vec::new(), announced: Vec::new(), repositories: Vec::new() };
        for file in self.changed(false)? {
            if !under(&file.path) {
                continue;
            }
            if file.in_conflict() {
                return Err(refused(format!("{} is in conflict. Resolve it first.", file.path)));
            }
            match file.folder {
                _ if file.path.ends_with('/') => found.repositories.push(file.path),
                '?' => found.new.push(file.path),
                'A' | 'R' | 'C' => found.announced.push(file.path),
                ' ' => {}
                _ => found.back.push(file.path),
            }
        }
        if found.back.is_empty() && found.new.is_empty() && found.announced.is_empty() {
            return Err(invalid("There is nothing to discard. What is staged has to be unstaged first."));
        }
        Ok(found)
    }

    fn examine_discard(&self, paths: &[String]) -> Result<Found, Error> {
        let files = self.to_discard(paths)?;
        let counts = self.ask_text(&["diff", "--numstat", "--no-renames", "-z"])?;
        let counts: HashMap<&str, (&str, &str)> = counts
            .split('\0')
            .filter_map(|line| {
                let mut fields = line.splitn(3, '\t');
                let (added, removed, path) = (fields.next()?, fields.next()?, fields.next()?);
                Some((path, (added, removed)))
            })
            .collect();
        let mut found = Found::default();
        for path in &files.back {
            let what = match counts.get(path.as_str()) {
                Some(("-", _)) | None => "changes".to_owned(),
                Some((added, removed)) => format!("{added} added and {removed} removed lines"),
            };
            found.lost.push(item(path, what));
        }
        for path in files.new.iter().chain(&files.announced) {
            found.lost.push(item(path, "new file, goes to the Recycle Bin"));
        }
        for path in files.back.iter().chain(&files.new).chain(&files.announced) {
            found.facts.push_str(&format!("{path} {}\n", stamp(&self.root.join(path))));
        }
        // Lines are put back to what is staged now.
        found.facts.push_str(&self.ask_line(&["rev-parse", "--verify", "--quiet", "HEAD"])?.unwrap_or_default());
        let name = |files: &[&String], many: &str| match files {
            [one] => (*one).clone(),
            files => format!("{} {many}", files.len()),
        };
        let back: Vec<&String> = files.back.iter().collect();
        let new: Vec<&String> = files.new.iter().chain(&files.announced).collect();
        let mut questions = Vec::new();
        if !back.is_empty() {
            questions.push(format!("Undo the changes to {}? This cannot be undone.", name(&back, "files")));
        }
        if !new.is_empty() {
            questions.push(format!("Move {} to the Recycle Bin?", name(&new, "new files")));
        }
        found.question = questions.join(" ");
        found.notes.push("What is staged stays.".to_owned());
        if !files.repositories.is_empty() {
            found.notes.push(format!("Left as they are, with a history of their own: {}.", files.repositories.join(", ")));
        }
        Ok(found)
    }

    fn examine_restore(&self, path: &str, commit: &str) -> Result<Found, Error> {
        let (path, commit) = (names::inside(path)?, names::id(commit)?);
        let there = self.git(READING, &["cat-file", "-e", &format!("{commit}:{path}")])?.worked();
        if !there {
            return Err(invalid(format!("{path} did not exist in that commit.")));
        }
        self.file_in_folder(&path)?;
        let changed = self.changed(true)?;
        let mut lost = Vec::new();
        for file in changed.iter().filter(|file| file.path == path) {
            if file.in_conflict() {
                return Err(refused(format!("{path} is in conflict. Resolve it first.")));
            }
            if file.folder != ' ' && file.folder != 'D' {
                lost.push(item(&path, say_changed(file)));
            }
        }
        Ok(Found {
            question: format!("Put {path} back as it was in {}?", &commit[..7]),
            notes: if lost.is_empty() { vec!["The present text stays in the history or in what is staged.".to_owned()] } else { Vec::new() },
            lost,
            facts: stamp(&self.root.join(&path)),
        })
    }

    /// Files that go back when an unfinished action is stopped.
    fn examine_step(&self, question: String) -> Result<Found, Error> {
        let mut found = Found { question, ..Found::default() };
        for file in self.changed(false)?.iter().filter(|file| !file.is_new()) {
            found.lost.push(item(&file.path, "merged or changed text"));
            found.facts.push_str(&stamp(&self.root.join(&file.path)));
        }
        Ok(found)
    }

    fn worktree_to_remove(&self, path: &Path) -> Result<Worktree, Error> {
        let worktree = self.worktrees()?.into_iter().find(|worktree| same_folder(&worktree.path, path));
        let worktree = worktree.ok_or_else(|| invalid("There is no such worktree."))?;
        if worktree.main || worktree.current {
            return Err(refused("The main worktree and the one that is open here cannot be removed."));
        }
        if let Some(why) = &worktree.locked {
            return Err(refused(format!("This worktree is locked. {why}")));
        }
        Ok(worktree)
    }

    fn examine_worktree(&self, path: &Path) -> Result<Found, Error> {
        let worktree = self.worktree_to_remove(path)?;
        let folder = worktree.path.display().to_string();
        let mut found = Found {
            question: format!("Remove the worktree {folder} with all files in it? This cannot be undone."),
            facts: worktree.commit.clone().unwrap_or_default(),
            ..Found::default()
        };
        if let Some(branch) = &worktree.branch {
            found.notes.push(format!("The branch {branch} stays."));
        }
        if worktree.missing {
            found.question = format!("Forget the worktree {folder}? Its folder no longer exists.");
            return Ok(found);
        }
        let link = folder_link_in(&worktree.path)
            .map_err(|error| Error::new(ErrorKind::Failed, format!("{folder} cannot be read: {error}")))?;
        if let Some(link) = link {
            return Err(refused(format!(
                "{} is a link to another folder. Remove that link first, so that the files behind it are safe.",
                link.display()
            )));
        }
        for file in changed_in(&worktree.path, &self.control, true)? {
            found.facts.push_str(&format!("{} {}\n", file.path, stamp(&worktree.path.join(&file.path))));
            found.lost.push(item(&file.path, say_changed(&file)));
        }
        if let (None, Some(commit)) = (&worktree.branch, &worktree.commit) {
            found.lost.extend(commits(self.only_from(commit, commit)?));
        }
        Ok(found)
    }

    fn do_it(&self, risk: &Risk) -> Result<Done, Error> {
        let done = |told: String| Ok(Done { told, ..Done::default() });
        match risk {
            Risk::Discard { paths } => {
                let files = self.to_discard(paths)?;
                let away: Vec<_> = files.new.iter().chain(&files.announced).collect();
                let away = away.into_iter().map(|path| self.file_in_folder(path)).collect::<Result<Vec<_>, _>>()?;
                if !away.is_empty() {
                    trash::delete_all(&away).map_err(|error| {
                        Error::new(ErrorKind::Failed, format!("The new files cannot be moved to the Recycle Bin: {error}"))
                    })?;
                }
                if !files.announced.is_empty() {
                    self.write_paths(&["rm", "--cached", "--quiet", "--force"], &files.announced)?;
                }
                if !files.back.is_empty() {
                    self.write_paths(&["restore", "--worktree"], &files.back)?;
                }
                done("Undid the changes.".to_owned())
            }
            Risk::DiscardLines { path, base, new, lines } => self.discard_lines(path, base, new, lines),
            Risk::RestoreFile { path, commit } => {
                let path = names::inside(path)?;
                self.write(&["restore", &format!("--source={}", names::id(commit)?), "--worktree", "--", &path])?;
                done(format!("Put {path} back."))
            }
            Risk::DeleteBranch { name } => {
                let name = names::plain("branch", name)?;
                let tip = self.ask_line(&["rev-parse", "--verify", "--quiet", &format!("refs/heads/{name}")])?;
                self.write(&["branch", "-D", "--", name])?;
                Ok(Done { told: format!("Deleted the branch {name}."), still_at: tip, ..Done::default() })
            }
            Risk::DeleteRemoteBranch { remote, name } => {
                let full = format!("refs/heads/{}", names::plain("branch", name)?);
                let tip = self.there_now(remote, &full)?;
                self.delete_there(remote, &full, &tip)?;
                Ok(Done { told: format!("Deleted {name} on {remote}."), still_at: Some(tip), ..Done::default() })
            }
            Risk::DeleteTag { name } => {
                let name = names::plain("tag", name)?;
                let id = self.ask_line(&["rev-parse", "--verify", "--quiet", &format!("refs/tags/{name}")])?;
                self.write(&["tag", "-d", "--", name])?;
                Ok(Done { told: format!("Deleted the tag {name}."), still_at: id, ..Done::default() })
            }
            Risk::DeleteRemoteTag { remote, name } => {
                let full = format!("refs/tags/{}", names::plain("tag", name)?);
                let id = self.there_now(remote, &full)?;
                self.delete_there(remote, &full, &id)?;
                Ok(Done { told: format!("Deleted the tag {name} on {remote}."), still_at: Some(id), ..Done::default() })
            }
            Risk::DropStash { id } => {
                self.write(&["stash", "drop", &self.stash_place(id)?])?;
                Ok(Done { told: "Deleted the stash.".to_owned(), still_at: Some(id.clone()), ..Done::default() })
            }
            Risk::ClearStashes => {
                self.write(&["stash", "clear"])?;
                done("Deleted all stashes.".to_owned())
            }
            Risk::RemoveRemote { name } => {
                self.write(&["remote", "remove", "--", &self.known_remote(name)?])?;
                done(format!("Removed the remote {name}."))
            }
            Risk::RemoveWorktree { path } => {
                let worktree = self.worktree_to_remove(path)?;
                self.write(&["worktree", "remove", "--force", "--", &worktree.path.to_string_lossy()])?;
                done("Removed the worktree.".to_owned())
            }
            Risk::Abort => {
                let operation = self.operation().ok_or_else(|| invalid("There is nothing to stop."))?;
                self.stop_operation(operation, "--abort")
            }
            Risk::SkipRebaseStep => self.stop_operation(Operation::Rebase, "--skip"),
            Risk::TakeSide { path, side } => {
                let path = self.check_in_conflict(path)?;
                let (option, stage) = match side {
                    MergeSide::Current => ("--ours", 2),
                    MergeSide::Incoming => ("--theirs", 3),
                };
                if self.has_side(&path, stage)? {
                    self.write(&["checkout", option, "--", &path])?;
                    self.write(&["add", "--", &path])?;
                } else {
                    self.write(&["rm", "--quiet", "--force", "--", &path])?;
                }
                done(format!("Resolved {path}."))
            }
        }
    }
}
