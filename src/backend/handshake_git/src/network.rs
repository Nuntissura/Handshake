//! Talking to remotes. Nothing here can overwrite commits of a remote.

use std::path::{Path, PathBuf};

use crate::{
    names,
    run::{run, Control, How, Output},
    Done, Error, ErrorKind, MergeHow, Network, PullHow, Repository,
};

pub(crate) const TALKING: How<'static> = How { input: None, may_stop: true, progress: true, unattended: false };

fn told(text: impl Into<String>) -> Done {
    Done { told: text.into(), ..Done::default() }
}

fn checked(output: Output) -> Result<(), Error> {
    if output.worked() {
        return Ok(());
    }
    let answers = String::from_utf8_lossy(&output.stdout);
    // `! <from>:<to> [rejected] (fetch first)`
    if answers.lines().any(|line| line.starts_with('!') && (line.contains("fetch first") || line.contains("non-fast-forward"))) {
        return Err(Error::new(ErrorKind::Refused, "The remote has commits that are not here yet. Pull first."));
    }
    if answers.lines().any(|line| line.starts_with('!') && line.contains("stale info")) {
        return Err(Error::new(ErrorKind::Changed, "It changed on the remote meanwhile. Nothing was deleted."));
    }
    Err(output.failure())
}

impl Repository {
    /// Ends when the stop of its [`Control`] is set.
    pub fn network(&self, action: &Network) -> Result<Done, Error> {
        self.needs_trust()?;
        match action {
            Network::Fetch { remote, prune, unattended } => self.fetch(remote.as_deref(), *prune, *unattended),
            Network::Pull { how } => self.pull(*how),
            Network::Push { branch, remote } => self.push(branch, remote.as_deref()),
            Network::PushTag { remote, name } => {
                let (remote, name) = (self.known_remote(remote)?, names::plain("tag", name)?);
                let tag = format!("refs/tags/{name}:refs/tags/{name}");
                checked(self.git(TALKING, &["push", "--porcelain", "--progress", "--", &remote, &tag])?)?;
                Ok(told(format!("Pushed the tag {name} to {remote}.")))
            }
        }
    }

    fn fetch(&self, remote: Option<&str>, prune: bool, unattended: bool) -> Result<Done, Error> {
        let remote = remote.map(|remote| self.known_remote(remote)).transpose()?;
        if remote.is_none() && self.remote_names()?.is_empty() {
            return Err(Error::new(ErrorKind::Invalid, "This repository has no remote."));
        }
        let mut args = vec!["fetch", "--progress"];
        args.push(if prune { "--prune" } else { "--no-prune" });
        match &remote {
            Some(remote) => args.extend(["--", remote]),
            None => args.push("--all"),
        }
        checked(self.git(How { unattended, ..TALKING }, &args)?)?;
        Ok(told("Fetched."))
    }

    fn pull(&self, how: PullHow) -> Result<Done, Error> {
        self.nothing_in_progress()?;
        let branch = self.current_branch()?
            .ok_or_else(|| Error::new(ErrorKind::Invalid, "Switch to a branch first."))?;
        let (remote, _) = self.goes_to(&branch)?;
        if remote != "." {
            self.fetch(Some(&remote), false, false)?;
        }
        let turn = self.turn();
        let _turn = turn.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let name = format!("refs/heads/{branch}");
        let upstream = self.ask_line(&["for-each-ref", "--format=%(upstream:short)", &name])?.unwrap_or_default();
        let mut done = match how {
            PullHow::Merge => self.merge(&upstream, MergeHow::Normal)?,
            PullHow::FastForwardOnly => self.merge(&upstream, MergeHow::FastForwardOnly)?,
            PullHow::Rebase => self.rebase(&upstream)?,
        };
        if done.conflicts.is_empty() {
            done.told = format!("Pulled {upstream}.");
        }
        Ok(done)
    }

    /// The remote of a branch and the full name of the branch there.
    fn goes_to(&self, branch: &str) -> Result<(String, String), Error> {
        let name = format!("refs/heads/{branch}");
        let text = self.ask_text(&["for-each-ref", "--format=%(upstream:remotename)%00%(upstream:remoteref)", &name])?;
        match text.trim_end().split_once('\0') {
            Some((remote, there)) if !remote.is_empty() && !there.is_empty() => Ok((remote.to_owned(), there.to_owned())),
            _ => Err(Error::new(ErrorKind::Invalid, format!("The branch {branch} does not follow a remote branch. Publish it first."))),
        }
    }

    fn push(&self, branch: &str, remote: Option<&str>) -> Result<Done, Error> {
        let branch = names::plain("branch", branch)?;
        let here = format!("refs/heads/{branch}");
        let mut args = vec!["push", "--porcelain", "--progress"];
        let (remote, there) = match remote {
            Some(remote) => {
                args.push("--set-upstream");
                (self.known_remote(remote)?, here.clone())
            }
            None => self.goes_to(branch)?,
        };
        if remote == "." {
            return Err(Error::new(ErrorKind::Invalid, format!("The branch {branch} follows another branch here, not a remote.")));
        }
        // Both full names, so that no setting can turn this into a forced push.
        let what = format!("{here}:{there}");
        args.extend(["--", &remote, &what]);
        checked(self.git(TALKING, &args)?)?;
        Ok(told(format!("Pushed {branch} to {remote}.")))
    }

    /// The commit or tag that a name has on the remote now.
    pub(crate) fn there_now(&self, remote: &str, name: &str) -> Result<String, Error> {
        let output = self.git(TALKING, &["ls-remote", "--", remote, name])?;
        if !output.worked() {
            return Err(output.failure());
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let found = text.lines().filter_map(|line| line.split_once('\t')).find(|(_, there)| *there == name);
        found
            .map(|(id, _)| id.to_owned())
            .ok_or_else(|| Error::new(ErrorKind::Changed, "It no longer exists on the remote. Fetch to see what is there."))
    }

    /// Delete a name on a remote, only while it still stands for `id`. The option with "force" in its name does
    /// exactly that check; a plain deletion would also remove commits that somebody pushed a moment ago.
    pub(crate) fn delete_there(&self, remote: &str, name: &str, id: &str) -> Result<(), Error> {
        let only_at = format!("--force-with-lease={name}:{id}");
        checked(self.git(TALKING, &["push", "--porcelain", "--progress", &only_at, "--", remote, &format!(":{name}")])?)
    }
}

/// Clone into the new folder `parent/name`. When it fails or is stopped, nothing of it remains.
pub fn clone_repository(url: &str, parent: &Path, name: &str, submodules: bool, control: &Control) -> Result<PathBuf, Error> {
    let url = names::address(url)?;
    let name = names::inside(name)?;
    if name.contains('/') {
        return Err(Error::new(ErrorKind::Invalid, "The new folder needs one name."));
    }
    let folder = parent.join(&name);
    // Made here, so that it is certain whose folder is removed after a failure.
    std::fs::create_dir(&folder).map_err(|error| match error.kind() {
        std::io::ErrorKind::AlreadyExists => Error::new(ErrorKind::Refused, format!("{name} already exists there.")),
        _ => Error::new(ErrorKind::Failed, format!("The folder {name} cannot be made: {error}")),
    })?;
    let mut args = vec!["clone", "--progress"];
    if submodules {
        args.push("--recurse-submodules");
    }
    args.extend(["--", url, &name]);
    // Nothing of the new repository runs yet; the filters and helpers are those of the person.
    let control = Control { trusted: true, ..control.clone() };
    let result = run(parent, &control, TALKING, &args).and_then(checked);
    if let Err(mut error) = result {
        if let Err(left) = std::fs::remove_dir_all(&folder) {
            error.reason.push_str(&format!("\nAn unfinished copy is still in {}: {left}", folder.display()));
        }
        return Err(error);
    }
    Ok(folder)
}
