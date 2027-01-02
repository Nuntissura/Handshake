//! The whole screen: one or more repositories, what was read of them, and what is asked next.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use handshake_git::{
    Answer, Blame, Branch, Change, CommitDetails, Done, Error, ErrorKind, FileChange, FileHistoryPage, Loss, Network,
    PullHow, Read, Remote, Risk, Side, Stash, State, Submodule, Tag, Worktree,
};

use crate::{BlameView, Changes, Drafts, Graph, Group, Merge, Message, Recall, Row, Selection, WholeSideOnly};

/// How many commits of the graph are read at once.
const PAGE: usize = 200;

/// What the host sends to `/workspaces/<id>/source-control/…` with `{"root": …}`:
/// - `Read`: `read` `{"read": …}`, answered by [`Reply::Answer`]
/// - `Change`: `change` `{"change": …}` and `Network`: `network` `{"network": …}`, answered by [`Reply::Done`]
/// - `Prepare`: `risk/prepare` `{"risk": …}`, answered by [`Reply::Loss`]
/// - `Perform`: `risk/perform` `{"risk": …, "seen": …}`, answered by [`Reply::Done`]
///
/// A refusal has the body of [`Error`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    Read(Read),
    Change(Change),
    Network(Network),
    Prepare(Risk),
    /// Only after a person said yes to the loss with this `seen`.
    Perform { risk: Risk, seen: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// Comes back with the answer.
    pub ticket: u64,
    pub root: PathBuf,
    pub ask: Ask,
}

/// The answer of the server.
#[derive(Debug)]
pub enum Reply {
    Answer(Answer),
    Loss(Loss),
    /// Of a change, network action or confirmed action.
    Done(Done),
}

/// What is running. Buttons that change something wait for it.
#[derive(Debug)]
pub struct Busy {
    pub ticket: u64,
    /// For example `Pushing…`.
    pub what: &'static str,
    /// A network action can be stopped; give the ticket to the host for it.
    pub can_stop: bool,
    /// The last thing that Git said about it.
    pub progress: String,
    /// What follows when it worked.
    then: Vec<Ask>,
    /// The message that is being committed.
    message: Option<String>,
}

/// Something that only a person may answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Question {
    /// It would lose work.
    Loss(Loss),
    /// Nothing is lost, but it may not be what was meant.
    Sure { text: Vec<String>, confirm: &'static str, then: Vec<Ask> },
}

/// Everything that is known of one repository.
#[derive(Default)]
pub struct RepositoryView {
    pub root: PathBuf,
    pub changes: Option<Changes>,
    pub state: Option<State>,
    pub selection: Selection,
    pub recall: Recall,
    pub branches: Vec<Branch>,
    pub tags: Vec<Tag>,
    pub remotes: Vec<Remote>,
    pub stashes: Vec<Stash>,
    pub worktrees: Vec<Worktree>,
    pub submodules: Vec<Submodule>,
    pub graph: Graph,
    /// A commit, stash or comparison that is open beside the graph.
    pub open_commit: Option<CommitDetails>,
    pub compared: Option<Vec<handshake_git::ChangedFile>>,
    pub file_changes: HashMap<(String, Side), FileChange>,
    pub blames: HashMap<String, BlameView>,
    pub file_histories: HashMap<String, FileHistoryPage>,
    pub line_history: Option<(String, Vec<handshake_git::Commit>)>,
    /// Files in conflict that are open in the merge view.
    pub merges: HashMap<String, Result<Merge, WholeSideOnly>>,
    pub question: Option<Question>,
    pub busy: Option<Busy>,
    /// What went wrong last; the person closes it.
    pub trouble: Option<String>,
    /// Nothing can be changed until the person trusts the folder.
    pub needs_trust: bool,
    /// What was done last, for the status bar.
    pub told: Option<String>,
    /// Automatic fetching does not work. It is shown beside the branch, and not as a message each time.
    pub fetch_trouble: Option<String>,
    waiting: HashMap<u64, Ask>,
    last_fetch: Option<i64>,
}

impl RepositoryView {
    fn paths(rows: &[&Row]) -> Vec<String> {
        rows.iter().flat_map(|row| row.git_paths()).collect()
    }
}

#[derive(Default)]
pub struct SourceControl {
    pub repositories: Vec<RepositoryView>,
    /// The one that is in front.
    pub shown: usize,
    pub drafts: Drafts,
    /// Fetch by itself after so many seconds; off when `None`.
    pub fetch_every: Option<i64>,
    /// Requests whose answer nobody needs any more. The host ends them, which also ends their Git.
    pub dropped: Vec<u64>,
    last_ticket: u64,
}

impl SourceControl {
    /// Show these repositories. What is known of one that stays is kept.
    pub fn open(&mut self, roots: Vec<PathBuf>) -> Vec<Request> {
        let front = self.repositories.get(self.shown).map(|view| view.root.clone());
        let mut old = std::mem::take(&mut self.repositories);
        let mut fresh = Vec::new();
        for root in roots {
            match old.iter().position(|view| view.root == root) {
                Some(at) => self.repositories.push(old.swap_remove(at)),
                None => {
                    fresh.push(self.repositories.len());
                    self.repositories.push(RepositoryView { root, ..RepositoryView::default() });
                }
            }
        }
        self.dropped.extend(old.iter().flat_map(|view| view.waiting.keys()));
        self.shown = self.repositories.iter().position(|view| Some(&view.root) == front.as_ref()).unwrap_or_default();
        fresh.into_iter().flat_map(|at| self.refresh(at)).collect()
    }

    /// For the badge on the icon.
    pub fn count(&self) -> usize {
        self.repositories.iter().filter_map(|view| view.changes.as_ref()).map(Changes::count).sum()
    }

    /// The repository of a file, for its letter in the explorer. With one inside another, the inner one.
    pub fn repository_of(&self, file: &Path) -> Option<usize> {
        let key = crate::same_file_key(file);
        let holds = |view: &RepositoryView| {
            key.strip_prefix(&crate::same_file_key(&view.root)).is_some_and(|rest| rest.starts_with('/'))
        };
        let inside = self.repositories.iter().enumerate().filter(|(_, view)| holds(view));
        inside.max_by_key(|(_, view)| view.root.as_os_str().len()).map(|(at, _)| at)
    }

    /// Read everything again that is on the screen.
    pub fn refresh(&mut self, at: usize) -> Vec<Request> {
        let Some(view) = self.repositories.get(at) else { return Vec::new() };
        let mut reads = vec![Read::Status, Read::State, Read::Branches, Read::Remotes, Read::Stashes];
        if view.graph.is_read() {
            // As much as was there, so that the place in the list stays.
            let limit = view.graph.commits.len().max(PAGE);
            reads.push(Read::Graph { skip: 0, limit, seen: None, only: view.graph.only.clone() });
        }
        reads.extend(view.file_changes.keys().map(|(path, side)| Read::FileChange { path: path.clone(), side: *side }));
        reads.into_iter().map(|read| self.send(at, Ask::Read(read))).collect()
    }

    /// Ask something that changes nothing. An older question of the same kind is dropped.
    pub fn read(&mut self, at: usize, read: Read) -> Option<Request> {
        (at < self.repositories.len()).then(|| self.send(at, Ask::Read(read)))
    }

    /// The first page of the graph, or the next one.
    pub fn read_graph(&mut self, at: usize, first: bool) -> Option<Request> {
        let graph = &self.repositories.get(at)?.graph;
        let (skip, seen) = if first { (0, None) } else { graph.next_page() };
        let only = graph.only.clone();
        self.read(at, Read::Graph { skip, limit: PAGE, seen, only })
    }

    /// Forget what was read for a file whose tab closes.
    pub fn close_file(&mut self, at: usize, path: &str) {
        let Some(view) = self.repositories.get_mut(at) else { return };
        view.file_changes.retain(|(open, _), _| open != path);
        view.blames.remove(path);
        view.file_histories.remove(path);
        view.merges.remove(path);
    }

    fn send(&mut self, at: usize, ask: Ask) -> Request {
        self.last_ticket += 1;
        let ticket = self.last_ticket;
        let view = &mut self.repositories[at];
        let older: Vec<u64> = view.waiting.iter().filter(|(_, old)| replaces(&ask, old)).map(|(old, _)| *old).collect();
        for old in older {
            view.waiting.remove(&old);
            self.dropped.push(old);
        }
        view.waiting.insert(ticket, ask.clone());
        Request { ticket, root: view.root.clone(), ask }
    }

    /// Start something that changes the repository. One at a time.
    fn start(&mut self, at: usize, mut asks: Vec<Ask>) -> Vec<Request> {
        let Some(view) = self.repositories.get_mut(at) else { return Vec::new() };
        if view.busy.is_some() {
            view.trouble = Some("Wait until Git is ready with the last action.".to_owned());
            return Vec::new();
        }
        if asks.is_empty() {
            return Vec::new();
        }
        let ask = asks.remove(0);
        view.trouble = None;
        let busy = Busy {
            ticket: 0,
            what: saying(&ask),
            can_stop: matches!(ask, Ask::Network(_)),
            progress: String::new(),
            message: match &ask {
                Ask::Change(Change::Commit { message }) => Some(message.clone()),
                Ask::Change(Change::Amend { message }) => message.clone(),
                _ => None,
            },
            then: asks,
        };
        let request = self.send(at, ask);
        self.repositories[at].busy = Some(Busy { ticket: request.ticket, ..busy });
        vec![request]
    }

    fn trouble(&mut self, at: usize, text: impl Into<String>) -> Vec<Request> {
        if let Some(view) = self.repositories.get_mut(at) {
            view.trouble = Some(text.into());
        }
        Vec::new()
    }

    /// Ask the person first when there is something to say.
    fn start_or_ask(&mut self, at: usize, text: Vec<String>, confirm: &'static str, then: Vec<Ask>) -> Vec<Request> {
        if text.is_empty() {
            return self.start(at, then);
        }
        if let Some(view) = self.repositories.get_mut(at) {
            view.question = Some(Question::Sure { text, confirm, then });
        }
        Vec::new()
    }

    // What a person does.

    /// `unsaved` are the files with text in the editor that is not saved.
    pub fn stage(&mut self, at: usize, rows: &[&Row], unsaved: &[PathBuf]) -> Vec<Request> {
        let Some(changes) = self.repositories.get(at).and_then(|view| view.changes.as_ref()) else { return Vec::new() };
        let mut text = Vec::new();
        if rows.iter().any(|row| row.group == Group::Merge) {
            text.push("Staging tells Git that the conflict in this file is resolved.".to_owned());
        }
        if let Some(row) = rows.iter().find(|row| row.is_repository()) {
            let name = row.path.trim_end_matches('/');
            text.push(format!("{name} is a repository of its own. Git would take only a link to it, no files."));
        }
        text.extend(unsaved_text(changes.unsaved_among(rows.iter().map(|row| row.path.as_str()), unsaved)));
        self.start_or_ask(at, text, "Stage", vec![Ask::Change(Change::Stage { paths: RepositoryView::paths(rows) })])
    }

    pub fn unstage(&mut self, at: usize, rows: &[&Row]) -> Vec<Request> {
        self.start(at, vec![Ask::Change(Change::Unstage { paths: RepositoryView::paths(rows) })])
    }

    /// Commit what is staged with the message of this repository, or everything when nothing is staged.
    pub fn commit(&mut self, at: usize, unsaved: &[PathBuf]) -> Vec<Request> {
        let Some(view) = self.repositories.get(at) else { return Vec::new() };
        let Some(changes) = &view.changes else { return Vec::new() };
        let message = self.drafts.get(&view.root).trim().to_owned();
        if Message(&message).is_empty() {
            return self.trouble(at, "Type a message for the commit first.");
        }
        if changes.group(Group::Merge).next().is_some() {
            return self.trouble(at, "Files are still in conflict. Resolve them before the commit.");
        }
        let staged: Vec<&Row> = changes.group(Group::Staged).collect();
        let all: Vec<&Row> = changes.group(Group::Changes).filter(|row| !row.is_repository()).collect();
        let merging = view.state.as_ref().is_some_and(|state| state.operation.is_some());
        let mut text = Vec::new();
        let mut asks = Vec::new();
        let taken = if !staged.is_empty() || merging {
            &staged
        } else if all.is_empty() {
            return self.trouble(at, "There is nothing to commit.");
        } else {
            let count = plural(all.len(), "file", "files");
            text.push(format!("Nothing is staged. Stage and commit everything that changed: {count}?"));
            asks.push(Ask::Change(Change::Stage { paths: RepositoryView::paths(&all) }));
            &all
        };
        text.extend(unsaved_text(changes.unsaved_among(taken.iter().map(|row| row.path.as_str()), unsaved)));
        asks.push(Ask::Change(Change::Commit { message }));
        self.start_or_ask(at, text, "Commit", asks)
    }

    /// Replace the last commit: with what is staged, and with the typed message when there is one.
    pub fn amend(&mut self, at: usize) -> Vec<Request> {
        let Some(view) = self.repositories.get(at) else { return Vec::new() };
        let message = Some(self.drafts.get(&view.root).trim().to_owned()).filter(|message| !message.is_empty());
        self.start(at, vec![Ask::Change(Change::Amend { message })])
    }

    pub fn change(&mut self, at: usize, change: Change) -> Vec<Request> {
        self.start(at, vec![Ask::Change(change)])
    }

    /// Write the merge of a file that has no open conflict left.
    pub fn resolve(&mut self, at: usize, path: &str) -> Vec<Request> {
        let merge = self.repositories.get(at).and_then(|view| view.merges.get(path));
        let Some(Ok(merge)) = merge else { return Vec::new() };
        match merge.resolve() {
            Ok(change) => self.change(at, change),
            Err(open) => self.trouble(at, format!("Choose for {} first.", plural(open, "more conflict", "more conflicts"))),
        }
    }

    pub fn network(&mut self, at: usize, action: Network) -> Vec<Request> {
        self.start(at, vec![Ask::Network(action)])
    }

    /// Pull and then push the branch, or publish it when it follows no remote branch yet.
    pub fn sync(&mut self, at: usize, how: PullHow) -> Vec<Request> {
        let Some(view) = self.repositories.get(at) else { return Vec::new() };
        let Some(branch) = view.state.as_ref().and_then(|state| state.branch.clone()) else {
            return self.trouble(at, "Switch to a branch first.");
        };
        let follows = view.state.as_ref().is_some_and(|state| state.upstream.is_some() && !state.upstream_gone);
        if follows {
            let push = Network::Push { branch, remote: None };
            return self.start(at, vec![Ask::Network(Network::Pull { how }), Ask::Network(push)]);
        }
        match &view.remotes[..] {
            [] => self.trouble(at, "This repository has no remote. Add one first."),
            [remote] => {
                let push = Network::Push { branch, remote: Some(remote.name.clone()) };
                self.start(at, vec![Ask::Network(push)])
            }
            _ => self.trouble(at, "There is more than one remote. Choose where to publish the branch."),
        }
    }

    /// Ask what an action would lose. The answer becomes a [`Question`].
    pub fn risk(&mut self, at: usize, risk: Risk, unsaved: &[PathBuf]) -> Vec<Request> {
        let Some(view) = self.repositories.get(at) else { return Vec::new() };
        let paths: Vec<&str> = match &risk {
            Risk::Discard { paths } => paths.iter().map(String::as_str).collect(),
            Risk::DiscardLines { path, .. } | Risk::RestoreFile { path, .. } | Risk::TakeSide { path, .. } => vec![path],
            _ => Vec::new(),
        };
        if view.changes.as_ref().is_some_and(|changes| changes.unsaved_among(paths, unsaved) > 0) {
            return self.trouble(at, "A file with text that is not saved is among them. Save or close it first; nothing was changed.");
        }
        self.start(at, vec![Ask::Prepare(risk)])
    }

    /// The answer of the person to the question of a repository. Call it only for a person, never for a model.
    pub fn answer(&mut self, at: usize, yes: bool) -> Vec<Request> {
        let question = self.repositories.get_mut(at).and_then(|view| view.question.take());
        match question.filter(|_| yes) {
            Some(Question::Loss(loss)) => self.start(at, vec![Ask::Perform { risk: loss.risk, seen: loss.seen }]),
            Some(Question::Sure { then, .. }) => self.start(at, then),
            None => Vec::new(),
        }
    }

    /// Fetch by itself when it is time. It shows no window and no message. `now` is in seconds.
    pub fn fetch_when_due(&mut self, now: i64) -> Vec<Request> {
        let Some(every) = self.fetch_every else { return Vec::new() };
        let mut requests = Vec::new();
        for at in 0..self.repositories.len() {
            let view = &mut self.repositories[at];
            let due = view.last_fetch.is_none_or(|last| now - last >= every);
            if !due || view.busy.is_some() || view.remotes.is_empty() {
                continue;
            }
            view.last_fetch = Some(now);
            let fetch = Network::Fetch { remote: None, prune: false, unattended: true };
            requests.push(self.send(at, Ask::Network(fetch)));
        }
        requests
    }

    /// What Git says while it talks to a remote.
    pub fn progress(&mut self, ticket: u64, text: &str) {
        let busy = self.repositories.iter_mut().filter_map(|view| view.busy.as_mut());
        if let Some(busy) = busy.into_iter().find(|busy| busy.ticket == ticket) {
            busy.progress = text.to_owned();
        }
    }

    // What the server answers.

    /// Take an answer and say what to ask next. An answer that nobody waits for is left out.
    pub fn finish(&mut self, ticket: u64, reply: Result<Reply, Error>) -> Vec<Request> {
        let found = self.repositories.iter().position(|view| view.waiting.contains_key(&ticket));
        let Some(at) = found else { return Vec::new() };
        let view = &mut self.repositories[at];
        let Some(ask) = view.waiting.remove(&ticket) else { return Vec::new() };
        let busy = view.busy.take_if(|busy| busy.ticket == ticket);
        match reply {
            Ok(Reply::Answer(answer)) => {
                self.take(at, ask, answer);
                Vec::new()
            }
            Ok(Reply::Loss(loss)) => {
                view.question = Some(Question::Loss(loss));
                Vec::new()
            }
            Ok(Reply::Done(done)) => self.finish_write(at, ask, busy, done),
            Err(error) => self.fail(at, ask, busy.is_some(), error),
        }
    }

    fn finish_write(&mut self, at: usize, ask: Ask, busy: Option<Busy>, done: Done) -> Vec<Request> {
        let view = &mut self.repositories[at];
        view.needs_trust = false;
        let Some(busy) = busy else {
            // Fetching by itself.
            view.fetch_trouble = None;
            return self.refresh(at);
        };
        if let Some(message) = &busy.message {
            // What was typed while Git was committing stays.
            if self.drafts.get(&view.root).trim() == message {
                self.drafts.set(&view.root, "");
            }
            view.recall = Recall::default();
        }
        if let Some(message) = done.message.filter(|_| Message(self.drafts.get(&view.root)).is_empty()) {
            self.drafts.set(&view.root, &message);
        }
        if let Ask::Change(Change::Resolve { path, .. }) | Ask::Perform { risk: Risk::TakeSide { path, .. }, .. } = &ask {
            view.merges.remove(path);
        }
        view.told = Some(done.told).filter(|told| !told.is_empty());
        if done.conflicts.is_empty() && !busy.then.is_empty() {
            return self.start(at, busy.then);
        }
        self.refresh(at)
    }

    fn fail(&mut self, at: usize, ask: Ask, was_busy: bool, error: Error) -> Vec<Request> {
        let view = &mut self.repositories[at];
        view.needs_trust |= error.kind == ErrorKind::NotTrusted;
        let quiet = matches!(ask, Ask::Network(Network::Fetch { unattended: true, .. }));
        if quiet {
            view.fetch_trouble = Some(error.reason);
            return Vec::new();
        }
        if let (ErrorKind::Changed, Ask::Read(Read::Graph { .. })) = (error.kind, &ask) {
            // Branches moved between two pages.
            return self.read_graph(at, true).into_iter().collect();
        }
        if let Ask::Read(Read::FileChange { path, side }) = &ask {
            // It was read before and is now gone or in conflict. The groups of changes show that.
            if view.file_changes.remove(&(path.clone(), *side)).is_some() {
                return Vec::new();
            }
        }
        if error.kind != ErrorKind::Stopped {
            view.trouble = Some(error.reason);
        }
        // An action that failed can have done a part.
        if was_busy { self.refresh(at) } else { Vec::new() }
    }

    fn take(&mut self, at: usize, ask: Ask, answer: Answer) {
        let view = &mut self.repositories[at];
        match answer {
            Answer::Status(status) => {
                let changes = Changes::new(view.root.clone(), status);
                view.selection.keep(&changes.rows);
                view.changes = Some(changes);
            }
            // The comparison with the editor asks for it itself.
            Answer::File(_) => {}
            Answer::State(state) => view.state = Some(state),
            Answer::Branches(branches) => view.branches = branches,
            Answer::Tags(tags) => view.tags = tags,
            Answer::Remotes(remotes) => view.remotes = remotes,
            Answer::Stashes(stashes) => view.stashes = stashes,
            Answer::Worktrees(worktrees) => view.worktrees = worktrees,
            Answer::Submodules(submodules) => view.submodules = submodules,
            Answer::FileChange(change) => {
                view.file_changes.insert((change.path.clone(), change.side), change);
            }
            Answer::Graph(page) => {
                let first = matches!(ask, Ask::Read(Read::Graph { skip: 0, .. }));
                view.graph.add(page, first);
            }
            Answer::Commit(details) => view.open_commit = Some(details),
            Answer::Compare(files) => view.compared = Some(files),
            Answer::FileHistory(page) => {
                let Ask::Read(Read::FileHistory { path, skip, .. }) = ask else { return };
                match view.file_histories.get_mut(&path).filter(|_| skip > 0) {
                    Some(known) => {
                        known.entries.extend(page.entries);
                        known.more = page.more;
                    }
                    None => drop(view.file_histories.insert(path, page)),
                }
            }
            Answer::LineHistory(commits) => {
                let Ask::Read(Read::LineHistory { path, .. }) = ask else { return };
                view.line_history = Some((path, commits));
            }
            Answer::Blame(blame) => {
                let Blame { path, .. } = &blame;
                view.blames.insert(path.clone(), BlameView::new(blame));
            }
            // The groups of changes name them too.
            Answer::Conflicts(_) => {}
            Answer::Conflict(conflict) => drop(view.merges.insert(conflict.path.clone(), Merge::new(conflict))),
            Answer::Messages(messages) => view.recall.set(messages),
        }
    }
}

/// Whether the answer to `new` makes the one to `old` useless.
fn replaces(new: &Ask, old: &Ask) -> bool {
    match (new, old) {
        (Ask::Read(Read::FileChange { path, side }), Ask::Read(Read::FileChange { path: other, side: there })) => {
            path == other && side == there
        }
        (Ask::Read(Read::Blame { path, .. }), Ask::Read(Read::Blame { path: other, .. }))
        | (Ask::Read(Read::FileHistory { path, .. }), Ask::Read(Read::FileHistory { path: other, .. }))
        | (Ask::Read(Read::Conflict { path }), Ask::Read(Read::Conflict { path: other })) => path == other,
        (Ask::Read(new), Ask::Read(old)) => std::mem::discriminant(new) == std::mem::discriminant(old),
        _ => false,
    }
}

fn saying(ask: &Ask) -> &'static str {
    match ask {
        Ask::Read(_) => "Reading…",
        Ask::Change(Change::Stage { .. }) => "Staging…",
        Ask::Change(Change::Unstage { .. }) => "Unstaging…",
        Ask::Change(Change::Commit { .. }) => "Committing…",
        Ask::Network(Network::Fetch { .. }) => "Fetching…",
        Ask::Network(Network::Pull { .. }) => "Pulling…",
        Ask::Network(_) => "Pushing…",
        Ask::Prepare(_) => "Looking what would be lost…",
        Ask::Change(_) | Ask::Perform { .. } => "Git is working…",
    }
}

fn plural(count: usize, one: &str, many: &str) -> String {
    if count == 1 { format!("1 {one}") } else { format!("{count} {many}") }
}

fn unsaved_text(count: usize) -> Option<String> {
    (count > 0).then(|| {
        let files = plural(count, "of these files has", "of these files have");
        format!("{files} text that is not saved yet. Git takes only what is saved.")
    })
}
