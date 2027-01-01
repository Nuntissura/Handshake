//! One repository, and the way from a request to the code that does it.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, PoisonError},
};

use crate::{
    names,
    run::{run, Control, How, Output, READING, WRITING},
    Answer, Change, Done, Error, ErrorKind, Operation, Read, State,
};

/// At most this much of a file is compared or returned as text.
pub(crate) const MAX_TEXT: usize = 4 * 1024 * 1024;

pub struct Repository {
    pub(crate) root: PathBuf,
    /// Where this worktree keeps its own state.
    pub(crate) git_dir: PathBuf,
    /// What all worktrees of the repository share.
    common_dir: PathBuf,
    pub(crate) control: Control,
}

/// One file as `git status` lists it.
pub(crate) struct Changed {
    pub index: char,
    pub folder: char,
    pub path: String,
}

impl Changed {
    pub fn in_conflict(&self) -> bool {
        matches!((self.index, self.folder), ('U', _) | (_, 'U') | ('A', 'A') | ('D', 'D'))
    }

    pub fn is_new(&self) -> bool {
        self.index == '?'
    }
}

impl Repository {
    /// The repository that holds `folder`.
    pub fn open(folder: &Path, control: Control) -> Result<Self, Error> {
        let output = run(
            folder,
            &control,
            READING,
            &["rev-parse", "--path-format=absolute", "--show-toplevel", "--git-dir", "--git-common-dir"],
        )?;
        if !output.worked() {
            let said = output.said();
            let kind = if said.contains("not a git repository") { ErrorKind::NotARepository } else { ErrorKind::Failed };
            return Err(Error::new(kind, said));
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let mut lines = text.lines().map(PathBuf::from);
        match (lines.next(), lines.next(), lines.next()) {
            (Some(root), Some(git_dir), Some(common_dir)) => Ok(Self { root, git_dir, common_dir, control }),
            _ => Err(Error::new(ErrorKind::Failed, "Git did not say where the repository is.")),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn read(&self, ask: &Read) -> Result<Answer, Error> {
        Ok(match ask {
            Read::State => Answer::State(self.state()?),
            Read::Branches => Answer::Branches(self.branches()?),
            Read::Tags => Answer::Tags(self.tags()?),
            Read::Remotes => Answer::Remotes(self.remotes()?),
            Read::Stashes => Answer::Stashes(self.stashes()?),
            Read::Worktrees => Answer::Worktrees(self.worktrees()?),
            Read::Submodules => Answer::Submodules(self.submodules()?),
            Read::FileChange { path, side } => Answer::FileChange(self.file_change(path, *side)?),
            Read::Graph { skip, limit, seen, only } => Answer::Graph(self.graph(*skip, *limit, seen.as_deref(), only)?),
            Read::Commit { id } => Answer::Commit(self.commit_details(id)?),
            Read::Compare { from, to } => Answer::Compare(self.compare(from, to)?),
            Read::FileHistory { path, skip, limit } => Answer::FileHistory(self.file_history(path, *skip, *limit)?),
            Read::LineHistory { path, first, last, limit } => {
                Answer::LineHistory(self.line_history(path, *first, *last, *limit)?)
            }
            Read::Blame { path, commit, text } => Answer::Blame(self.blame(path, commit.as_deref(), text.as_deref())?),
            Read::Conflicts => Answer::Conflicts(self.conflicts()?),
            Read::Conflict { path } => Answer::Conflict(self.conflict(path)?),
            Read::Messages { limit } => Answer::Messages(self.messages(*limit)?),
        })
    }

    pub fn change(&self, change: &Change) -> Result<Done, Error> {
        let turn = self.turn();
        let _turn = turn.lock().unwrap_or_else(PoisonError::into_inner);
        match change {
            Change::StageLines { path, base, new, lines } => self.stage_lines(path, base, new, lines),
            Change::UnstageLines { path, base, new, lines } => self.unstage_lines(path, base, new, lines),
            Change::CreateBranch { name, from, switch } => self.create_branch(name, from.as_deref(), *switch),
            Change::Switch { to } => self.switch(to),
            Change::RenameBranch { from, to } => self.rename_branch(from, to),
            Change::SetUpstream { branch, upstream } => self.set_upstream(branch, upstream.as_deref()),
            Change::Merge { from, how } => self.merge(from, *how),
            Change::Rebase { onto } => self.rebase(onto),
            Change::CherryPick { commit } => self.pick("cherry-pick", commit),
            Change::Revert { commit } => self.pick("revert", commit),
            Change::Continue => self.go_on(),
            Change::Amend { message } => self.amend(message.as_deref()),
            Change::UndoLastCommit => self.undo_last_commit(),
            Change::StashPush { message, what, paths } => self.stash_push(message, *what, paths),
            Change::StashApply { id } => self.stash_apply(id, false),
            Change::StashPop { id } => self.stash_apply(id, true),
            Change::StashBranch { id, name } => self.stash_branch(id, name),
            Change::CreateTag { name, at, message } => self.create_tag(name, at.as_deref(), message),
            Change::AddRemote { name, url } => self.add_remote(name, url),
            Change::RenameRemote { from, to } => self.rename_remote(from, to),
            Change::SetRemoteUrl { name, url } => self.set_remote_url(name, url),
            Change::AddWorktree { path, branch, new_from } => self.add_worktree(path, branch, new_from.as_deref()),
            Change::Resolve { path, text, seen } => self.resolve(path, text, seen),
        }
    }

    /// Changes of one repository wait for each other, because most of them look first and write then.
    pub(crate) fn turn(&self) -> Arc<Mutex<()>> {
        static TURNS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
        let mut turns = TURNS.get_or_init(Mutex::default).lock().unwrap_or_else(PoisonError::into_inner);
        turns.entry(self.common_dir.clone()).or_default().clone()
    }

    // Running Git in this repository.

    pub(crate) fn git(&self, how: How, args: &[&str]) -> Result<Output, Error> {
        run(&self.root, &self.control, how, args)
    }

    /// What a reading command answers.
    pub(crate) fn ask(&self, args: &[&str]) -> Result<Vec<u8>, Error> {
        let output = self.git(READING, args)?;
        if output.worked() { Ok(output.stdout) } else { Err(output.failure()) }
    }

    pub(crate) fn ask_text(&self, args: &[&str]) -> Result<String, Error> {
        Ok(String::from_utf8_lossy(&self.ask(args)?).into_owned())
    }

    /// One line, or `None` when Git has no answer.
    pub(crate) fn ask_line(&self, args: &[&str]) -> Result<Option<String>, Error> {
        let output = self.git(READING, args)?;
        let line = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        Ok((output.worked() && !line.is_empty()).then_some(line))
    }

    pub(crate) fn write(&self, args: &[&str]) -> Result<(), Error> {
        self.write_with(None, args)
    }

    pub(crate) fn write_with(&self, input: Option<&[u8]>, args: &[&str]) -> Result<(), Error> {
        let output = self.git(How { input, ..WRITING }, args)?;
        if output.worked() { Ok(()) } else { Err(output.failure()) }
    }

    /// One command for many files. They go in through the input, because a command line is limited.
    pub(crate) fn write_paths(&self, command: &[&str], paths: &[String]) -> Result<(), Error> {
        let mut args = command.to_vec();
        args.extend(["--pathspec-from-file=-", "--pathspec-file-nul"]);
        self.write_with(Some(paths.join("\0").as_bytes()), &args)
    }

    // What more than one action needs to know.

    pub(crate) fn head(&self) -> Result<Option<String>, Error> {
        self.ask_line(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
    }

    pub(crate) fn current_branch(&self) -> Result<Option<String>, Error> {
        self.ask_line(&["symbolic-ref", "--quiet", "--short", "HEAD"])
    }

    /// The full id of a branch, remote branch, tag or commit.
    pub(crate) fn commit_of(&self, name: &str) -> Result<String, Error> {
        let plain = if name == "HEAD" { name } else { names::plain("branch, tag or commit", name)? };
        self.ask_line(&["rev-parse", "--verify", "--quiet", "--end-of-options", &format!("{plain}^{{commit}}")])?
            .ok_or_else(|| Error::new(ErrorKind::Invalid, format!("There is no branch, tag or commit {plain}.")))
    }

    /// Changed files; with `ignored` also those that Git leaves out.
    pub(crate) fn changed(&self, ignored: bool) -> Result<Vec<Changed>, Error> {
        changed_in(&self.root, &self.control, ignored)
    }

    pub(crate) fn conflicts(&self) -> Result<Vec<String>, Error> {
        let text = self.ask_text(&["diff", "--name-only", "--diff-filter=U", "-z"])?;
        let mut paths: Vec<String> = text.split('\0').filter(|path| !path.is_empty()).map(str::to_owned).collect();
        paths.dedup();
        Ok(paths)
    }

    pub(crate) fn operation(&self) -> Option<Operation> {
        let there = |name: &str| self.git_dir.join(name).exists();
        // A rebase uses the other files for its steps, so it goes first.
        if there("rebase-merge") || there("rebase-apply") {
            Some(Operation::Rebase)
        } else if there("MERGE_HEAD") {
            Some(Operation::Merge)
        } else if there("CHERRY_PICK_HEAD") {
            Some(Operation::CherryPick)
        } else if there("REVERT_HEAD") {
            Some(Operation::Revert)
        } else {
            None
        }
    }

    fn state(&self) -> Result<State, Error> {
        let branch = self.current_branch()?;
        let commit = self.head()?;
        let mut state = State {
            upstream: None,
            upstream_gone: false,
            outgoing: Vec::new(),
            incoming: Vec::new(),
            operation: self.operation(),
            conflicts: self.conflicts()?.len(),
            branch,
            commit,
        };
        if let Some(branch) = &state.branch {
            let name = format!("refs/heads/{branch}");
            let text = self.ask_text(&["for-each-ref", "--format=%(upstream:short)%00%(upstream:track,nobracket)", &name])?;
            if let Some((upstream, track)) = text.trim_end().split_once('\0').filter(|(upstream, _)| !upstream.is_empty()) {
                state.upstream = Some(upstream.to_owned());
                state.upstream_gone = track == "gone";
            }
        }
        if state.upstream.is_some() && !state.upstream_gone && state.commit.is_some() {
            let ids = |range: &str| -> Result<Vec<String>, Error> {
                Ok(self.ask_text(&["rev-list", "--max-count=1000", range])?.lines().map(str::to_owned).collect())
            };
            state.outgoing = ids("@{upstream}..HEAD")?;
            state.incoming = ids("HEAD..@{upstream}")?;
        }
        Ok(state)
    }

    /// Run a command that can stop at conflicts. Those are an outcome, not a failure.
    pub(crate) fn write_until_conflict(&self, input: Option<&[u8]>, args: &[&str], told: &str) -> Result<Done, Error> {
        let output = self.git(How { input, ..WRITING }, args)?;
        let conflicts = self.conflicts()?;
        if !conflicts.is_empty() {
            let told = "Some files changed on both sides. Resolve them to go on.".to_owned();
            return Ok(Done { told, conflicts, ..Done::default() });
        }
        if output.worked() { Ok(Done { told: told.to_owned(), ..Done::default() }) } else { Err(output.failure()) }
    }

    /// Before an action that can itself lead to conflicts.
    pub(crate) fn nothing_in_progress(&self) -> Result<(), Error> {
        if self.operation().is_some() || !self.conflicts()?.is_empty() {
            return Err(Error::new(
                ErrorKind::Refused,
                "A merge, rebase or other action is not finished yet. Finish or stop it first.",
            ));
        }
        Ok(())
    }
}

pub(crate) fn changed_in(folder: &Path, control: &Control, ignored: bool) -> Result<Vec<Changed>, Error> {
    let mut args = vec!["status", "--porcelain=v1", "-z", "--untracked-files=all"];
    if ignored {
        args.push("--ignored");
    }
    let output = run(folder, control, READING, &args)?;
    if !output.worked() {
        return Err(output.failure());
    }
    let mut files = Vec::new();
    let mut records = output.stdout.split(|byte| *byte == 0);
    while let Some(record) = records.next() {
        let [index, folder, b' ', path @ ..] = record else { continue };
        let (index, folder) = (*index as char, *folder as char);
        if matches!(index, 'R' | 'C') || matches!(folder, 'R' | 'C') {
            // The old name.
            records.next();
        }
        files.push(Changed { index, folder, path: String::from_utf8_lossy(path).into_owned() });
    }
    Ok(files)
}
