//! Branches, tags, remotes and stashes, and the actions that join or move commits.

use crate::{
    names,
    run::{without_sign_in, READING},
    Branch, Done, Error, ErrorKind, MergeHow, Operation, Remote, Repository, Stash, StashWhat, SwitchTo, Tag,
};

fn told(text: impl Into<String>) -> Done {
    Done { told: text.into(), ..Done::default() }
}

fn refused(reason: impl Into<String>) -> Error {
    Error::new(ErrorKind::Refused, reason)
}

impl Operation {
    fn command(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Rebase => "rebase",
            Self::CherryPick => "cherry-pick",
            Self::Revert => "revert",
        }
    }
}

impl Repository {
    // Branches.

    pub(crate) fn branches(&self) -> Result<Vec<Branch>, Error> {
        let text = self.ask_text(&[
            "for-each-ref",
            "--format=%(refname)%00%(objectname)%00%(committerdate:unix)%00%(contents:subject)%00%(HEAD)%00\
             %(upstream:short)%00%(upstream:track,nobracket)%00%(worktreepath)%00%(symref)",
            "refs/heads",
            "refs/remotes",
        ])?;
        let branch = |line: &str| {
            let fields: Vec<&str> = line.split('\0').collect();
            let [name, commit, time, subject, head, upstream, track, worktree, points_to] = fields[..] else { return None };
            if !points_to.is_empty() {
                // `origin/HEAD` is only another name.
                return None;
            }
            let count = |word: &str| {
                track.split(", ").find_map(|part| part.strip_prefix(word)).and_then(|count| count.trim().parse().ok())
            };
            Some(Branch {
                name: name.strip_prefix("refs/heads/").or_else(|| name.strip_prefix("refs/remotes/"))?.to_owned(),
                remote: name.starts_with("refs/remotes/"),
                current: head == "*",
                commit: commit.to_owned(),
                time: time.parse().unwrap_or_default(),
                subject: subject.to_owned(),
                upstream: (!upstream.is_empty()).then(|| upstream.to_owned()),
                upstream_gone: track == "gone",
                ahead: count("ahead").unwrap_or_default(),
                behind: count("behind").unwrap_or_default(),
                worktree: (!worktree.is_empty()).then(|| worktree.into()),
            })
        };
        Ok(text.lines().filter_map(branch).collect())
    }

    fn new_branch_name<'a>(&self, name: &'a str) -> Result<&'a str, Error> {
        let name = names::plain("branch", name)?;
        self.ask_line(&["check-ref-format", "--branch", name])?
            .ok_or_else(|| Error::new(ErrorKind::Invalid, format!("\"{name}\" cannot be the name of a branch.")))?;
        Ok(name)
    }

    pub(crate) fn create_branch(&self, name: &str, from: Option<&str>, switch: bool) -> Result<Done, Error> {
        let name = self.new_branch_name(name)?;
        let from = from.map(|from| self.commit_of(from)).transpose()?;
        let mut args = if switch { vec!["switch", "--no-track", "-c", name] } else { vec!["branch", "--no-track", name] };
        args.extend(from.as_deref());
        self.write(&args)?;
        Ok(told(if switch { format!("Made the branch {name} and switched to it.") } else { format!("Made the branch {name}.") }))
    }

    /// Git itself refuses to overwrite changed files here.
    pub(crate) fn switch(&self, to: &SwitchTo) -> Result<Done, Error> {
        self.nothing_in_progress()?;
        let loose = self.only_at("HEAD")?;
        if self.current_branch()?.is_none() && !loose.is_empty() {
            return Err(refused("There are new commits here that are on no branch. Make a branch for them first."));
        }
        match to {
            SwitchTo::Branch(name) => {
                let name = names::plain("branch", name)?;
                self.write(&["switch", "--no-guess", name])?;
                Ok(told(format!("Now on the branch {name}.")))
            }
            SwitchTo::RemoteBranch(name) => {
                let name = names::plain("branch", name)?;
                let (_, short) = self.split_remote(name)?;
                self.write(&["switch", "--track", "-c", &short, &format!("refs/remotes/{name}")])?;
                Ok(told(format!("Now on the branch {short}, which follows {name}.")))
            }
            SwitchTo::Commit(name) => {
                self.write(&["switch", "--detach", &self.commit_of(name)?])?;
                Ok(told(format!("Looking at {name} without a branch.")))
            }
        }
    }

    /// `origin/work` as the remote and the branch. A remote can itself have a `/` in its name.
    fn split_remote(&self, name: &str) -> Result<(String, String), Error> {
        let remotes = self.remote_names()?;
        let found = remotes.into_iter().filter_map(|remote| {
            let branch = name.strip_prefix(&remote)?.strip_prefix('/')?.to_owned();
            Some((remote, branch))
        });
        found
            .max_by_key(|(remote, _)| remote.len())
            .ok_or_else(|| Error::new(ErrorKind::Invalid, format!("{name} is not a branch of a remote.")))
    }

    pub(crate) fn rename_branch(&self, from: &str, to: &str) -> Result<Done, Error> {
        let (from, to) = (names::plain("branch", from)?, self.new_branch_name(to)?);
        // With a small -m Git refuses a name that is in use.
        self.write(&["branch", "-m", from, to])?;
        Ok(told(format!("The branch {from} is now called {to}.")))
    }

    pub(crate) fn set_upstream(&self, branch: &str, upstream: Option<&str>) -> Result<Done, Error> {
        let branch = names::plain("branch", branch)?;
        match upstream {
            Some(upstream) => {
                let upstream = names::plain("branch", upstream)?;
                self.write(&["branch", &format!("--set-upstream-to={upstream}"), branch])?;
                Ok(told(format!("{branch} now follows {upstream}.")))
            }
            None => {
                self.write(&["branch", "--unset-upstream", branch])?;
                Ok(told(format!("{branch} no longer follows a remote branch.")))
            }
        }
    }

    /// Commits that only `name` leads to, newest first. `name` is `HEAD` or a full name such as `refs/heads/work`.
    pub(crate) fn only_at(&self, name: &str) -> Result<Vec<String>, Error> {
        match self.ask_line(&["rev-parse", "--verify", "--quiet", &format!("{name}^{{commit}}")])? {
            Some(tip) => self.only_from(&tip, name),
            None => Ok(Vec::new()),
        }
    }

    /// Commits behind `tip` that no branch, remote branch or tag other than `except` leads to.
    pub(crate) fn only_from(&self, tip: &str, except: &str) -> Result<Vec<String>, Error> {
        let except = format!("--exclude={except}");
        // Each list of names needs its own exception.
        let text = self.ask_text(&[
            "log", "--format=%h %s", tip, "--not", &except, "--glob=refs/heads/*", &except, "--glob=refs/remotes/*",
            &except, "--glob=refs/tags/*",
        ])?;
        Ok(text.lines().map(str::to_owned).collect())
    }

    // Joining and rewriting commits.

    pub(crate) fn merge(&self, from: &str, how: MergeHow) -> Result<Done, Error> {
        self.nothing_in_progress()?;
        self.commit_of(from)?;
        let from = from.trim();
        let how = match how {
            MergeHow::Normal => "--ff",
            MergeHow::FastForwardOnly => "--ff-only",
            MergeHow::AlwaysCommit => "--no-ff",
            MergeHow::Squash => "--squash",
        };
        self.write_until_conflict(None, &["merge", "--no-edit", how, from], &format!("Merged {from}."))
    }

    /// Whether any of the commits from `range` is already on a remote. Rewriting it would then need a force push.
    fn shared(&self, range: &[&str]) -> Result<bool, Error> {
        let count = |more: &[&str]| -> Result<String, Error> {
            self.ask_text(&[&["rev-list", "--count"], range, more].concat())
        };
        Ok(count(&[])? != count(&["--not", "--remotes"])?)
    }

    pub(crate) fn rebase(&self, onto: &str) -> Result<Done, Error> {
        self.nothing_in_progress()?;
        let target = self.commit_of(onto)?;
        if self.shared(&["HEAD", &format!("^{target}")])? {
            return Err(refused("Some of these commits are already on a remote. A rebase would rewrite them; merge instead."));
        }
        self.write_until_conflict(None, &["rebase", &target], &format!("Rebased onto {onto}."))
    }

    pub(crate) fn pick(&self, command: &str, commit: &str) -> Result<Done, Error> {
        self.nothing_in_progress()?;
        let commit = names::id(commit)?;
        let parents = self.ask_text(&["log", "--no-walk", "--format=%P", commit, "--"])?;
        let mut args = vec![command];
        if command == "revert" {
            args.push("--no-edit");
        }
        if parents.trim().contains(' ') {
            // Of a merge, take what it brought into the branch that it was made on.
            args.extend(["-m", "1"]);
        }
        args.push(commit);
        let short = &commit[..7];
        let done = if command == "revert" { format!("Undid {short} with a new commit.") } else { format!("Copied {short} to this branch.") };
        self.write_until_conflict(None, &args, &done).or_else(|error| {
            if self.leave_when_empty()? {
                return Err(Error::new(ErrorKind::Invalid, "These changes are already here."));
            }
            Err(error)
        })
    }

    /// Git stays halfway when a cherry-pick or revert changes nothing. End it then; no file is touched.
    fn leave_when_empty(&self) -> Result<bool, Error> {
        let Some(operation @ (Operation::CherryPick | Operation::Revert)) = self.operation() else { return Ok(false) };
        if !self.conflicts()?.is_empty() || !self.git(READING, &["diff", "--cached", "--quiet"])?.worked() {
            return Ok(false);
        }
        self.write(&[operation.command(), "--quit"])?;
        Ok(true)
    }

    pub(crate) fn go_on(&self) -> Result<Done, Error> {
        let Some(operation) = self.operation() else {
            return Err(Error::new(ErrorKind::Invalid, "There is nothing to go on with."));
        };
        if !self.conflicts()?.is_empty() {
            return Err(refused("Some files are still in conflict. Resolve them first."));
        }
        self.write_until_conflict(None, &[operation.command(), "--continue"], "Done.").or_else(|error| {
            if self.leave_when_empty()? {
                return Ok(told("Nothing was left to commit."));
            }
            Err(error)
        })
    }

    pub(crate) fn stop_operation(&self, operation: Operation, how: &str) -> Result<Done, Error> {
        self.write_until_conflict(None, &[operation.command(), how], "Done.")
    }

    /// The last commit, when it may still be replaced.
    fn own_last_commit(&self) -> Result<(), Error> {
        self.nothing_in_progress()?;
        if self.head()?.is_none() {
            return Err(Error::new(ErrorKind::Invalid, "There is no commit yet."));
        }
        if self.shared(&["HEAD", "--max-count=1"])? {
            return Err(refused("The last commit is already on a remote. Undo it with a new commit (revert) instead."));
        }
        Ok(())
    }

    pub(crate) fn amend(&self, message: Option<&str>) -> Result<Done, Error> {
        self.own_last_commit()?;
        match message.map(str::trim) {
            Some("") => return Err(Error::new(ErrorKind::Invalid, "The message is empty.")),
            Some(message) => self.write_with(Some(message.as_bytes()), &["commit", "--amend", "-F", "-"])?,
            None => self.write(&["commit", "--amend", "--no-edit"])?,
        }
        Ok(told("Changed the last commit."))
    }

    pub(crate) fn undo_last_commit(&self) -> Result<Done, Error> {
        self.own_last_commit()?;
        let old = self.ask_text(&["log", "--max-count=1", "--format=%H%x00%P%x00%B"])?;
        let mut fields = old.splitn(3, '\0');
        let (id, parents) = (fields.next().unwrap_or_default(), fields.next().unwrap_or_default());
        let message = fields.next().unwrap_or_default().trim_end().to_owned();
        match parents.split(' ').filter(|parent| !parent.is_empty()).collect::<Vec<_>>()[..] {
            [] => self.write(&["update-ref", "-d", "HEAD", id])?,
            [parent] => self.write(&["reset", "--soft", parent])?,
            _ => return Err(refused("The last commit is a merge. Undo it with a new commit (revert) instead.")),
        }
        Ok(Done { message: Some(message), still_at: Some(id.to_owned()), ..told("Undid the last commit. Its changes are staged.") })
    }

    // Tags.

    pub(crate) fn tags(&self) -> Result<Vec<Tag>, Error> {
        let text = self.ask_text(&[
            "for-each-ref",
            "--sort=-creatordate",
            "--format=%(refname:lstrip=2)%00%(objectname)%00%(*objectname)%00%(creatordate:unix)%00%(contents:subject)",
            "refs/tags",
        ])?;
        let tag = |line: &str| {
            let fields: Vec<&str> = line.split('\0').collect();
            let [name, object, points_to, time, subject] = fields[..] else { return None };
            Some(Tag {
                name: name.to_owned(),
                commit: if points_to.is_empty() { object } else { points_to }.to_owned(),
                time: time.parse().unwrap_or_default(),
                subject: subject.to_owned(),
            })
        };
        Ok(text.lines().filter_map(tag).collect())
    }

    pub(crate) fn create_tag(&self, name: &str, at: Option<&str>, message: &str) -> Result<Done, Error> {
        let name = names::plain("tag", name)?;
        let at = self.commit_of(at.unwrap_or("HEAD"))?;
        if message.trim().is_empty() {
            self.write(&["tag", "--no-sign", name, &at])?;
        } else {
            self.write_with(Some(message.trim().as_bytes()), &["tag", "-a", "-F", "-", name, &at])?;
        }
        Ok(told(format!("Made the tag {name}.")))
    }

    // Remotes.

    pub(crate) fn remote_names(&self) -> Result<Vec<String>, Error> {
        Ok(self.ask_text(&["remote"])?.lines().map(str::to_owned).collect())
    }

    /// The name of a remote that exists, so that it cannot be an address or an option.
    pub(crate) fn known_remote(&self, name: &str) -> Result<String, Error> {
        self.remote_names()?
            .into_iter()
            .find(|known| known == name)
            .ok_or_else(|| Error::new(ErrorKind::Invalid, format!("There is no remote {}.", without_sign_in(name))))
    }

    pub(crate) fn remotes(&self) -> Result<Vec<Remote>, Error> {
        let mut remotes = Vec::new();
        for name in self.remote_names()? {
            let url = |args: &[&str]| -> Result<String, Error> {
                Ok(without_sign_in(&self.ask_line(&[&["remote", "get-url"], args, &["--", &name]].concat())?.unwrap_or_default()))
            };
            let (fetch_url, push_url) = (url(&[])?, url(&["--push"])?);
            remotes.push(Remote { name, fetch_url, push_url });
        }
        Ok(remotes)
    }

    pub(crate) fn add_remote(&self, name: &str, url: &str) -> Result<Done, Error> {
        let (name, url) = (names::plain("remote", name)?, names::address(url)?);
        self.write(&["remote", "add", "--", name, url])?;
        Ok(told(format!("Added the remote {name}.")))
    }

    pub(crate) fn rename_remote(&self, from: &str, to: &str) -> Result<Done, Error> {
        let (from, to) = (self.known_remote(from)?, names::plain("remote", to)?);
        self.write(&["remote", "rename", "--", &from, to])?;
        Ok(told(format!("The remote {from} is now called {to}.")))
    }

    pub(crate) fn set_remote_url(&self, name: &str, url: &str) -> Result<Done, Error> {
        let (name, url) = (self.known_remote(name)?, names::address(url)?);
        self.write(&["remote", "set-url", "--", &name, url])?;
        Ok(told(format!("Changed the address of {name}.")))
    }

    // Stashes.

    pub(crate) fn stashes(&self) -> Result<Vec<Stash>, Error> {
        let text = self.ask_text(&["stash", "list", "-z", "--format=tformat:%H%x00%ct%x00%gs"])?;
        let fields: Vec<&str> = text.split('\0').collect();
        let stash = |part: &[&str]| Stash {
            id: part[0].to_owned(),
            time: part[1].parse().unwrap_or_default(),
            message: part[2].to_owned(),
        };
        Ok(fields.chunks_exact(3).map(stash).collect())
    }

    /// The place of a stash in the list. It moves when others come and go, so a request names the commit.
    pub(crate) fn stash_place(&self, id: &str) -> Result<String, Error> {
        let place = self.stashes()?.iter().position(|stash| stash.id == id);
        place
            .map(|place| format!("stash@{{{place}}}"))
            .ok_or_else(|| Error::new(ErrorKind::Changed, "This stash no longer exists."))
    }

    pub(crate) fn stash_push(&self, message: &str, what: StashWhat, paths: &[String]) -> Result<Done, Error> {
        self.nothing_in_progress()?;
        if self.head()?.is_none() {
            return Err(Error::new(ErrorKind::Invalid, "Make a first commit before stashing."));
        }
        let before = self.stashes()?.len();
        let paths = names::all_inside(paths)?;
        let message = message.trim();
        let mut args = vec!["stash", "push"];
        match what {
            StashWhat::Changed => {}
            StashWhat::WithNew => args.push("--include-untracked"),
            StashWhat::StagedOnly => args.push("--staged"),
        }
        if !message.is_empty() {
            args.extend(["-m", message]);
        }
        if paths.is_empty() {
            self.write(&args)?;
        } else {
            let paths: Vec<String> = paths.iter().map(|path| format!(":(literal){path}")).collect();
            self.write_paths(&args, &paths)?;
        }
        if self.stashes()?.len() == before {
            return Err(Error::new(ErrorKind::Invalid, "There is nothing to stash."));
        }
        Ok(told("Stashed the changes."))
    }

    /// Git keeps the stash when taking it out leads to conflicts.
    pub(crate) fn stash_apply(&self, id: &str, drop: bool) -> Result<Done, Error> {
        self.nothing_in_progress()?;
        let place = self.stash_place(id)?;
        let command = if drop { "pop" } else { "apply" };
        let done = "Took the changes out of the stash.";
        // With --index what was staged is staged again. Git refuses that before it does anything when the staged
        // part no longer fits; then without.
        let mut done = match self.write_until_conflict(None, &["stash", command, "--index", &place], done) {
            Err(error) if error.reason.contains("Try without --index") => {
                self.write_until_conflict(None, &["stash", command, &place], done)?
            }
            other => other?,
        };
        if !done.conflicts.is_empty() {
            done.told = "Some files changed on both sides. Resolve them; the stash is still there.".to_owned();
        }
        Ok(done)
    }

    pub(crate) fn stash_branch(&self, id: &str, name: &str) -> Result<Done, Error> {
        self.nothing_in_progress()?;
        let (name, place) = (self.new_branch_name(name)?, self.stash_place(id)?);
        self.write_until_conflict(None, &["stash", "branch", name, &place], &format!("Made the branch {name} from the stash."))
    }
}
