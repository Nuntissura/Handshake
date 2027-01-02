use std::collections::VecDeque;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use handshake_code_editor_language_server::EditProposal;
use handshake_code_editor_panels_model::{normalized_path_key, path_from_lsp_uri};
use handshake_code_editor_workspace_edit::{plan as plan_edit, Applied, Failure, OpenDocument, Plan, Step};
use lsp_types::{
    DocumentChangeOperation, DocumentChanges, FileChangeType, FileEvent, OneOf, Url, WorkspaceEdit,
};

use crate::host::{Answer, Editor, Tasks};
use crate::{By, TrustedFolders};

/// An edit that waits for a yes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    pub label: String,
    pub steps: Vec<ShownStep>,
    /// It deletes files, so only a person can say yes.
    pub deletes: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShownStep {
    /// What would happen.
    pub sentence: String,
    /// Where it changes text.
    pub places: Vec<Place>,
}

/// Lines that change, from `line` on, which counts from 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub line: usize,
    pub before: Vec<String>,
    pub after: Vec<String>,
}

/// One by one when there stay as many lines, as with a rename. Otherwise all between the first and the last change.
fn places(step: &Step) -> Vec<Place> {
    let Step::Text { before, after, .. } = step else { return Vec::new() };
    let (before, after): (Vec<&str>, Vec<&str>) = (before.lines().collect(), after.lines().collect());
    let owned = |lines: &[&str]| lines.iter().map(|line| (*line).to_owned()).collect();
    if before.len() == after.len() {
        let differ = before.iter().zip(&after).enumerate().filter(|(_, (before, after))| before != after);
        let place = |(at, (before, after)): (usize, (&&str, &&str))| Place {
            line: at + 1,
            before: owned(&[before]),
            after: owned(&[after]),
        };
        return differ.map(place).collect();
    }
    let start = before.iter().zip(&after).take_while(|(before, after)| before == after).count();
    let (before, after) = (&before[start..], &after[start..]);
    let end = before.iter().rev().zip(after.iter().rev()).take_while(|(before, after)| before == after).count();
    let (before, after) = (&before[..before.len() - end], &after[..after.len() - end]);
    vec![Place { line: start + 1, before: owned(before), after: owned(after) }]
}

pub(crate) struct Wanted {
    pub label: String,
    pub edit: WorkspaceEdit,
    pub folder: PathBuf,
    /// The server that waits for the outcome, when it was its idea.
    pub proposal: Option<EditProposal>,
}

impl Wanted {
    fn refused(self, why: &str) {
        if let Some(proposal) = self.proposal {
            proposal.refused(why);
        }
    }
}

struct Done {
    label: String,
    applied: Applied,
    changes: Vec<FileEvent>,
    /// The tabs of files that have another place now: from, to.
    moved: Vec<(PathBuf, PathBuf)>,
}

/// What is left to do in the tabs when the files have been put back.
struct Undone {
    label: String,
    changes: Vec<FileEvent>,
    moved: Vec<(PathBuf, PathBuf)>,
}

#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Planning(Wanted),
    Asking(Wanted, Plan, Shown),
    Applying(Wanted, Vec<FileEvent>, Vec<(PathBuf, Option<PathBuf>)>),
    Undoing(Undone, Vec<(PathBuf, String, String)>),
    /// Files were changed but the text of a tab was not as it should be, so they are put back.
    PuttingBack,
}

/// One edit at a time: planned, shown, done as a whole. The last one can be undone as a whole.
#[derive(Default)]
pub(crate) struct Edits {
    waiting: VecDeque<Wanted>,
    phase: Phase,
    last: Option<Done>,
}

/// An open document with the text that it has now.
struct Open {
    id: String,
    path: PathBuf,
    text: String,
    unsaved: bool,
}

fn open_now(editor: &dyn Editor) -> Vec<Open> {
    let open = |document: crate::Document| {
        let path = path_from_lsp_uri(&Url::parse(&editor.uri(&document.id)?).ok()?)?;
        let (text, unsaved) = (editor.text(&document.id), editor.is_unsaved(&document.id));
        Some(Open { id: document.id, path, text, unsaved })
    };
    editor.documents().into_iter().filter_map(open).collect()
}

fn for_plan(open: &[Open]) -> Vec<OpenDocument<'_>> {
    open.iter().map(|open| OpenDocument { path: &open.path, text: &open.text, unsaved: open.unsaved }).collect()
}

fn same(one: &Path, other: &Path) -> bool {
    normalized_path_key(one) == normalized_path_key(other)
}

impl Edits {
    pub(crate) fn want(&mut self, wanted: Wanted) {
        self.waiting.push_back(wanted);
    }

    pub(crate) fn shown(&self) -> Option<&Shown> {
        match &self.phase {
            Phase::Asking(_, _, shown) => Some(shown),
            _ => None,
        }
    }

    pub(crate) fn can_undo(&self) -> Option<&str> {
        self.last.as_ref().filter(|_| matches!(self.phase, Phase::Idle)).map(|done| done.label.as_str())
    }

    /// Takes the next edit when nothing else is going on.
    pub(crate) fn go_on(&mut self, editor: &dyn Editor, trust: &Arc<TrustedFolders>, tasks: &Tasks) {
        if !matches!(self.phase, Phase::Idle) {
            return;
        }
        let Some(wanted) = self.waiting.pop_front() else { return };
        let (edit, folder, trust, open) =
            (wanted.edit.clone(), wanted.folder.clone(), Arc::clone(trust), open_now(editor));
        self.phase = Phase::Planning(wanted);
        tasks.blocking(move || Answer::Planned(plan_edit(&edit, &folder, &*trust, &for_plan(&open))));
    }

    pub(crate) fn planned(&mut self, plan: Result<Plan, String>, editor: &dyn Editor) -> Option<String> {
        let Phase::Planning(wanted) = std::mem::take(&mut self.phase) else { return None };
        let unsaved = |plan: &Plan| {
            let moves = |open: &Open| open.unsaved && !plan.place_of(&open.path).is_some_and(|to| to == open.path);
            open_now(editor).into_iter().find(moves)
        };
        let plan = plan.and_then(|plan| match unsaved(&plan) {
            Some(open) => Err(format!("{} would get another place. Save it first.", open.path.display())),
            None => Ok(plan),
        });
        match plan {
            Ok(plan) if plan.steps().is_empty() => {
                let told = format!("{}: nothing to change.", wanted.label);
                if let Some(proposal) = wanted.proposal {
                    proposal.applied();
                }
                Some(told)
            }
            Ok(plan) => {
                let steps = plan.sentences().into_iter().zip(plan.steps());
                let steps = steps.map(|(sentence, step)| ShownStep { sentence, places: places(step) }).collect();
                let deletes = plan.steps().iter().any(|step| matches!(step, Step::Delete { .. }));
                let shown = Shown { label: wanted.label.clone(), steps, deletes };
                self.phase = Phase::Asking(wanted, plan, shown);
                None
            }
            Err(why) => {
                let told = format!("{}: {why}", wanted.label);
                wanted.refused(&why);
                Some(told)
            }
        }
    }

    /// `without`: the places of [`Shown`] that stay as they are, as the number of the step and of the place in it.
    pub(crate) fn answer(
        &mut self,
        yes: bool,
        without: &[(usize, usize)],
        by: By,
        editor: &dyn Editor,
        trust: &Arc<TrustedFolders>,
        tasks: &Tasks,
    ) -> Result<(), String> {
        let Phase::Asking(wanted, plan, shown) = std::mem::take(&mut self.phase) else { return Ok(()) };
        if !yes {
            wanted.refused("The person did not want it.");
            return Ok(());
        }
        if by == By::Model && shown.deletes {
            self.phase = Phase::Asking(wanted, plan, shown);
            return Err("This edit deletes files, so a person has to say yes.".to_owned());
        }
        let left = left_out(&shown, plan.steps(), without);
        let edit = (!left.is_empty()).then(|| without_lines(wanted.edit.clone(), &left));
        let mut open = open_now(editor);
        let moves = |open: &Open| plan.place_of(&open.path).is_none_or(|to| to != open.path);
        let moved = open.iter().filter(|open| moves(open)).map(|open| (open.path.clone(), plan.place_of(&open.path)));
        let moved: Vec<_> = moved.collect();
        // The new text of a file with another place goes into the file: its tab opens it again there.
        open.retain(|open| open.unsaved || !moves(open));
        let (wanted_folder, wanted_edit) = (wanted.folder.clone(), wanted.edit.clone());
        self.phase = Phase::Applying(wanted, changes(plan.steps()), moved);
        let (folder, trust) = (wanted_folder, Arc::clone(trust));
        tasks.blocking(move || Answer::Applied((|| {
            let open = for_plan(&open);
            let Some(edit) = edit else { return plan.apply(&*trust, &open) };
            // What the person saw must still be what happens.
            if plan_edit(&wanted_edit, &folder, &*trust, &open)?.steps() != plan.steps() {
                return Err("The files have changed since. Look at the edit again.".to_owned().into());
            }
            plan_edit(&edit, &folder, &*trust, &open)?.apply(&*trust, &open)
        })()));
        Ok(())
    }

    /// The files are done; now the texts of the tabs. The second value is what changed on disk.
    pub(crate) fn applied(
        &mut self,
        applied: Result<Applied, Failure>,
        editor: &mut dyn Editor,
        tasks: &Tasks,
    ) -> (String, Vec<FileEvent>) {
        let Phase::Applying(wanted, changes, moved) = std::mem::take(&mut self.phase) else {
            return Default::default();
        };
        let label = wanted.label.clone();
        let applied = match applied {
            Ok(applied) => applied,
            Err(failure) => {
                wanted.refused(&failure.why);
                return (format!("{label}: {}", in_words(&failure)), changes);
            }
        };
        let texts: Vec<_> =
            applied.texts.iter().map(|text| (text.path.clone(), text.before.clone(), text.after.clone())).collect();
        if let Err(path) = put(&texts, &label, editor) {
            wanted.refused("The text changed meanwhile.");
            self.phase = Phase::PuttingBack;
            tasks.blocking(move || Answer::Undone(applied.undo()));
            return (format!("{label}: not done, {} changed meanwhile.", path.display()), changes);
        }
        for (from, to) in &moved {
            editor.moved(from, to.as_deref());
        }
        if let Some(proposal) = wanted.proposal {
            proposal.applied();
        }
        let moved = moved.into_iter().filter_map(|(from, to)| Some((from, to?))).collect();
        self.last = Some(Done { label: label.clone(), applied, changes: changes.clone(), moved });
        (format!("{label}: done."), changes)
    }

    /// Undoes the last edit in all files and tabs, or in none.
    pub(crate) fn undo(&mut self, editor: &dyn Editor, tasks: &Tasks) -> Result<(), String> {
        if !matches!(self.phase, Phase::Idle) {
            return Err("Another edit is going on.".to_owned());
        }
        let Some(done) = self.last.take() else { return Err("There is no edit to undo.".to_owned()) };
        let open = open_now(editor);
        let as_left = |path: &Path, text: &str| open.iter().any(|open| same(&open.path, path) && open.text == text);
        if let Some(text) = done.applied.texts.iter().find(|text| !as_left(&text.path, &text.after)) {
            let why = format!("{} has changed since or is closed, so nothing was undone.", text.path.display());
            self.last = Some(done);
            return Err(why);
        }
        if let Some((_, to)) =
            done.moved.iter().find(|(_, to)| open.iter().any(|open| same(&open.path, to) && open.unsaved))
        {
            let why = format!("{} has unsaved changes, so nothing was undone.", to.display());
            self.last = Some(done);
            return Err(why);
        }
        let Done { label, applied, changes, moved } = done;
        let back = applied.texts.iter().map(|text| (text.path.clone(), text.after.clone(), text.before.clone()));
        let back = back.collect();
        tasks.blocking(move || Answer::Undone(applied.undo()));
        self.phase = Phase::Undoing(Undone { label, changes, moved }, back);
        Ok(())
    }

    pub(crate) fn undone(
        &mut self,
        outcome: Result<(), Failure>,
        editor: &mut dyn Editor,
    ) -> (Option<String>, Vec<FileEvent>) {
        match std::mem::take(&mut self.phase) {
            Phase::PuttingBack => (outcome.err().map(|failure| in_words(&failure)), Vec::new()),
            Phase::Undoing(done, texts) => {
                let label = done.label;
                let changes = done.changes.into_iter().map(turned).collect();
                // Files that could not all be put back: the tabs still belong to what was put back.
                let failed = outcome.err();
                if failed.as_ref().is_some_and(|failure| failure.left.is_empty() && failure.in_the_bin.is_empty()) {
                    return (failed.map(|failure| in_words(&failure)), Vec::new());
                }
                let missed = put(&texts, &format!("Undo {label}"), editor).err();
                for (from, to) in &done.moved {
                    editor.moved(to, Some(from));
                }
                let told = match (failed, missed) {
                    (Some(failure), _) => in_words(&failure),
                    (None, Some(path)) => {
                        format!("{label}: undone in the files, but {} changed meanwhile.", path.display())
                    }
                    (None, None) => format!("{label}: undone."),
                };
                (Some(told), changes)
            }
            other => {
                self.phase = other;
                (None, Vec::new())
            }
        }
    }
}

/// A file, and the lines of it that stay as they are, from 0. `None`: all of them.
type LeftOut = (PathBuf, Option<Vec<Range<u32>>>);

fn left_out(shown: &Shown, steps: &[Step], without: &[(usize, usize)]) -> Vec<LeftOut> {
    let of_step = |(at, (shown, step)): (usize, (&ShownStep, &Step))| {
        let Step::Text { path, .. } = step else { return None };
        let places = without.iter().filter(|(step, _)| *step == at);
        let lines: Vec<_> = places
            .filter_map(|(_, place)| shown.places.get(*place))
            .map(|place| place.line as u32 - 1..(place.line - 1 + place.before.len()) as u32)
            .collect();
        if lines.is_empty() {
            return None;
        }
        let all = lines.len() == shown.places.len();
        Some((path.clone(), (!all).then_some(lines)))
    };
    shown.steps.iter().zip(steps).enumerate().filter_map(of_step).collect()
}

fn without_lines(mut edit: WorkspaceEdit, left: &[LeftOut]) -> WorkspaceEdit {
    let stays = |uri: &Url, range: &lsp_types::Range| {
        let path = path_from_lsp_uri(uri);
        let lines = path.and_then(|path| left.iter().find(|(own, _)| same(own, &path))).map(|(_, lines)| lines);
        lines.is_some_and(|lines| {
            let touches = |lines: &Range<u32>| range.start.line < lines.end && range.end.line >= lines.start;
            lines.as_ref().is_none_or(|lines| lines.iter().any(touches))
        })
    };
    let of_document = |edit: &mut lsp_types::TextDocumentEdit| {
        let uri = edit.text_document.uri.clone();
        edit.edits.retain(|edit| {
            let range = match edit {
                OneOf::Left(edit) => &edit.range,
                OneOf::Right(edit) => &edit.text_edit.range,
            };
            !stays(&uri, range)
        });
    };
    for (uri, edits) in edit.changes.iter_mut().flatten() {
        edits.retain(|edit| !stays(uri, &edit.range));
    }
    match &mut edit.document_changes {
        Some(DocumentChanges::Edits(edits)) => edits.iter_mut().for_each(of_document),
        Some(DocumentChanges::Operations(operations)) => {
            for operation in operations {
                if let DocumentChangeOperation::Edit(edit) = operation {
                    of_document(edit);
                }
            }
        }
        None => {}
    }
    edit
}

/// All texts or none. The error is the document that no longer has the text it should have.
fn put(texts: &[(PathBuf, String, String)], label: &str, editor: &mut dyn Editor) -> Result<(), PathBuf> {
    let open = open_now(editor);
    let mut found = Vec::new();
    for (path, before, after) in texts {
        let document = open.iter().find(|open| same(&open.path, path) && open.text == *before);
        found.push((document.ok_or_else(|| path.clone())?, before, after));
    }
    for (document, before, after) in found {
        if !editor.put_text(&document.id, before, after, label) {
            return Err(document.path.clone());
        }
    }
    Ok(())
}

fn in_words(failure: &Failure) -> String {
    let mut words = failure.why.clone();
    if !failure.left.is_empty() {
        words += &format!(" Left as it is: {}.", failure.left.join("; "));
    }
    if !failure.in_the_bin.is_empty() {
        let paths: Vec<_> = failure.in_the_bin.iter().map(|path| path.display().to_string()).collect();
        words += &format!(" In the Recycle Bin: {}.", paths.join(", "));
    }
    words
}

/// What the servers have to know. That a file got another text is said too when it is open: then it does no harm.
fn changes(steps: &[Step]) -> Vec<FileEvent> {
    let event = |path: &Path, kind| Url::from_file_path(path).ok().map(|uri| FileEvent::new(uri, kind));
    let events = steps.iter().flat_map(|step| match step {
        Step::Text { path, .. } => [event(path, FileChangeType::CHANGED), None],
        Step::Create { path } => [event(path, FileChangeType::CREATED), None],
        Step::Rename { from, to } => [event(from, FileChangeType::DELETED), event(to, FileChangeType::CREATED)],
        Step::Delete { path, .. } => [event(path, FileChangeType::DELETED), None],
    });
    events.flatten().collect()
}

fn turned(event: FileEvent) -> FileEvent {
    let kind = match event.typ {
        FileChangeType::CREATED => FileChangeType::DELETED,
        FileChangeType::DELETED => FileChangeType::CREATED,
        other => other,
    };
    FileEvent::new(event.uri, kind)
}
