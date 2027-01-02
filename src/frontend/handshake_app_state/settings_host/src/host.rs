use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::Instant;

use handshake_app_state_language_host::{By, TrustedFolders, Wake};
use handshake_app_state_session::AuthenticatedContext;
use handshake_code_editor_files::DiskText;
use handshake_code_editor_language_server::FolderTrust;
use handshake_settings_backend::SettingsBackend;
use handshake_settings_registry::Level;
use handshake_settings_saving::{Answer as Kept, Failure, Saving};
use handshake_settings_values::{Account, Change, Folder, Proposal, Settings};
use serde_json::Value;
use tokio::runtime::Handle;

use crate::folder::{self, FolderFile};
use crate::Options;

enum Answer {
    Kept { sign_in: u64, answer: Kept },
    Proposals { sign_in: u64, result: Result<Vec<Proposal>, Failure> },
    TakenAway { sign_in: u64, proposal: Proposal, result: Result<(), Failure> },
    Read { folder: PathBuf, result: Result<DiskText, String>, trusted: bool, decisions: u64 },
    Written { folder: PathBuf, result: Result<(), String> },
    /// By [`SettingsHost::store_now`].
    Stored { saving: Saving, account: Account },
}

/// Work away from the thread of the window.
#[derive(Clone)]
struct Tasks {
    runtime: Handle,
    answers: mpsc::Sender<Answer>,
    wake: Wake,
}

impl Tasks {
    fn say(&self, answer: Answer) {
        // Nobody listens any more when the app ends.
        let _ = self.answers.send(answer);
        (self.wake)();
    }

    fn blocking(&self, work: impl FnOnce() -> Answer + Send + 'static) {
        let tasks = self.clone();
        self.runtime.spawn_blocking(move || tasks.say(work()));
    }

    fn online(&self, work: impl std::future::Future<Output = Answer> + Send + 'static) {
        let tasks = self.clone();
        self.runtime.spawn(async move { tasks.say(work.await) });
    }
}

#[derive(Default)]
pub struct Update {
    /// Draw again at this moment.
    pub wake: Option<Instant>,
    /// Something changed: give every part its options again.
    pub options: Option<Arc<Options>>,
}

pub struct SettingsHost {
    settings: Settings,
    saving: Saving,
    backend: Option<SettingsBackend>,
    person: Option<String>,
    /// Goes up with every sign-in, so that an answer to an earlier one is known.
    sign_in: u64,
    tasks: Tasks,
    answers: mpsc::Receiver<Answer>,
    trust: Option<Arc<TrustedFolders>>,
    /// The decisions that the folders were looked up with.
    decided: Option<BTreeMap<PathBuf, bool>>,
    /// Goes up when a decision about a folder changed.
    decisions: u64,
    workspace: Option<String>,
    folder: Option<PathBuf>,
    /// The folder of now, and those before it that are still being written.
    files: BTreeMap<PathBuf, FolderFile>,
    proposals: Vec<Proposal>,
    /// Made, but not yet kept with the account.
    accepted: Vec<Proposal>,
    options: Arc<Options>,
    /// The revision of the settings that `options` were made from.
    made_from: Option<u64>,
    told: Vec<String>,
}

fn only_a_person(by: By) -> Result<(), String> {
    match by {
        By::Person => Ok(()),
        By::Model => Err("Only a person can change settings. A model can propose a change.".to_owned()),
    }
}

fn reason(failure: Failure) -> String {
    match failure {
        Failure::Changed => "another device changed it meanwhile".to_owned(),
        Failure::Unavailable(why) | Failure::Refused(why) => why,
    }
}

impl SettingsHost {
    /// The error is a mistake in the code of Handshake.
    pub fn new(runtime: Handle, wake: Wake) -> Result<Self, String> {
        let (sender, answers) = mpsc::channel();
        let settings = Settings::new(Arc::new(handshake_settings_catalogue::registry()?), Account::default());
        let options = Arc::new(Options::read(&settings)?);
        Ok(Self {
            settings,
            saving: Saving::default(),
            backend: None,
            person: None,
            sign_in: 0,
            tasks: Tasks { runtime, answers: sender, wake },
            answers,
            trust: None,
            decided: None,
            decisions: 0,
            workspace: None,
            folder: None,
            files: BTreeMap::new(),
            proposals: Vec::new(),
            accepted: Vec::new(),
            options,
            made_from: None,
            told: Vec::new(),
        })
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    pub fn options(&self) -> Arc<Options> {
        Arc::clone(&self.options)
    }

    /// Asks the app to draw again. For the pages around the settings that work on a thread of their own.
    pub fn wake(&self) -> Wake {
        Arc::clone(&self.tasks.wake)
    }

    /// Messages for the person. Each is given once.
    pub fn take_told(&mut self) -> Vec<String> {
        std::mem::take(&mut self.told)
    }

    // The account.

    /// After every sign-in, also when the same person signs in again because the session ended; changes that were not
    /// kept yet go along then.
    pub fn signed_in(&mut self, address: &str, account: Arc<AuthenticatedContext>, now: Instant) {
        let person = account.account_id.clone();
        self.become_person(Some(person));
        self.backend = Some(SettingsBackend::new(address, account));
        self.saving.try_again(now);
        self.look_for_proposals();
    }

    /// The person signs out. An ended session is not that: then the settings stay until the next sign-in.
    pub fn signed_out(&mut self) {
        self.become_person(None);
        self.backend = None;
    }

    fn become_person(&mut self, person: Option<String>) {
        self.sign_in += 1;
        if self.person != person {
            self.proposals.clear();
            self.accepted.clear();
            self.saving.set_person(person.as_deref(), &mut self.settings);
            self.person = person;
        }
    }

    /// The settings of the person are there and can be changed.
    pub fn is_loaded(&self) -> bool {
        self.saving.is_loaded()
    }

    /// Something is not kept yet, with the account or in a folder.
    pub fn has_unsaved(&self) -> bool {
        self.saving.has_unsaved() || self.files.values().any(FolderFile::is_busy)
    }

    /// Why the settings of the person cannot be loaded or kept now.
    pub fn problem(&self) -> Option<&str> {
        self.saving.problem()
    }

    /// The person asks for it after a problem.
    pub fn try_again(&mut self, now: Instant) {
        self.saving.try_again(now);
    }

    /// Keeps every change without waiting for more, for when the person signs out or the window closes. It sends when
    /// that is done or failed, also when nobody calls [`update`](Self::update) any more.
    pub fn store_now(&mut self) -> mpsc::Receiver<()> {
        let (done, stored) = mpsc::channel();
        let busy = self.files.iter().filter(|(_, file)| file.is_busy());
        let files: Vec<_> = busy.map(|(folder, file)| (folder.clone(), Arc::clone(&file.disk))).collect();
        let saving = self.backend.clone().and_then(|backend| Some((backend, self.saving.finish()?)));
        let (tasks, mut settings) = (self.tasks.clone(), self.settings.clone());
        self.tasks.runtime.spawn(async move {
            for (folder, disk) in files {
                let here = tasks.clone();
                let write = move || here.say(Answer::Written { result: disk.write(&folder), folder });
                // It ends with an error only when the runtime ends.
                let _ = tasks.runtime.spawn_blocking(write).await;
            }
            if let Some((backend, mut saving)) = saving {
                let (mut answers, mut asked_nothing) = (Vec::new(), 0);
                // After loading, one round only makes the next one send.
                while saving.has_unsaved() && saving.problem().is_none() && asked_nothing < 2 {
                    saving.save_now(Instant::now());
                    let asked = saving.update(Instant::now(), std::mem::take(&mut answers), &mut settings);
                    asked_nothing = if asked.requests.is_empty() { asked_nothing + 1 } else { 0 };
                    for request in asked.requests {
                        answers.push(backend.run(request).await);
                    }
                }
                tasks.say(Answer::Stored { saving, account: settings.account().clone() });
            }
            let _ = done.send(());
        });
        stored
    }

    // Changes.

    pub fn set_workspace(&mut self, id: Option<String>) {
        if id != self.workspace {
            // The backend answers about settings only while a workspace is open.
            if id.is_some() && !self.saving.is_loaded() {
                self.saving.try_again(Instant::now());
            }
            self.workspace.clone_from(&id);
        }
        self.settings.set_workspace(id);
    }

    /// Checks the change, makes it and keeps it with the account a moment later.
    pub fn change(&mut self, change: Change, by: By, now: Instant) -> Result<(), String> {
        only_a_person(by)?;
        self.saving.change(change, &mut self.settings, now)
    }

    /// Chooses a value in the settings of the folder, or takes the choice away.
    pub fn change_in_folder(&mut self, key: &str, language: Option<&str>, value: Option<&Value>, by: By) -> Result<(), String> {
        only_a_person(by)?;
        let folder = self.folder.clone().ok_or("No folder is open.")?;
        let file = self.files.get(&folder).filter(|file| file.is_read);
        if file.is_none() {
            return Err("The settings of this folder are not read yet.".to_owned());
        }
        let text = self.settings.folder_text(key, language, value)?;
        self.put_in_folder(folder, text);
        Ok(())
    }

    /// The text of the settings of the folder, and whether the person trusts the folder. `None` without a folder, and
    /// until it is read.
    pub fn folder_text(&self) -> Option<(&str, bool)> {
        let file = self.files.get(self.folder.as_ref()?).filter(|file| file.is_read)?;
        Some((&file.text, file.trusted))
    }

    /// The whole text, from the JSON editor. `before` is the text that the person started from.
    pub fn change_folder_text(&mut self, before: &str, after: String, by: By) -> Result<(), String> {
        only_a_person(by)?;
        let (now, _) = self.folder_text().ok_or("The settings of this folder are not read yet.")?;
        if now != before {
            return Err("The settings of this folder changed meanwhile. Copy your text, then take it back here.".to_owned());
        }
        if let Some(folder) = self.folder.clone() {
            self.put_in_folder(folder, after);
        }
        Ok(())
    }

    fn put_in_folder(&mut self, folder: PathBuf, text: String) {
        if let Some(file) = self.files.get_mut(&folder) {
            if file.text != text {
                file.disk.give(text.clone());
                file.text = text;
            }
        }
        self.show_folder();
        self.write(&folder);
    }

    // The folder on disk.

    /// The folders that the signed-in person trusts; without them none is trusted.
    pub fn set_trust(&mut self, trust: Option<Arc<TrustedFolders>>) {
        let same = match (&self.trust, &trust) {
            (Some(before), Some(now)) => Arc::ptr_eq(before, now),
            (None, None) => true,
            _ => false,
        };
        if !same {
            self.trust = trust;
            self.decided = None;
        }
    }

    /// The folder that the person works in.
    pub fn set_folder(&mut self, folder: Option<PathBuf>) {
        if self.folder == folder {
            return;
        }
        self.folder = folder;
        self.files.retain(|_, file| file.is_busy());
        if let Some(folder) = self.folder.clone() {
            self.files.entry(folder.clone()).or_default();
            self.read(folder);
        }
        self.show_folder();
    }

    pub fn folder(&self) -> Option<&Path> {
        self.folder.as_deref()
    }

    /// The `.vscode/settings.json` of the folder changed on disk.
    pub fn folder_changed(&mut self) {
        if let Some(folder) = self.folder.clone() {
            self.read(folder);
        }
    }

    fn show_folder(&mut self) {
        let file = self.folder.as_ref().and_then(|folder| self.files.get(folder)).filter(|file| file.is_read);
        self.settings.set_folder(file.map(|file| Folder { text: file.text.clone(), trusted: file.trusted }));
    }

    fn read(&self, folder: PathBuf) {
        let (trust, decisions) = (self.trust.clone(), self.decisions);
        self.tasks.blocking(move || {
            let trusted = trust.is_some_and(|trust| trust.is_trusted(&folder));
            Answer::Read { result: folder::read(&folder), folder, trusted, decisions }
        });
    }

    fn write(&mut self, folder: &Path) {
        let Some(file) = self.files.get_mut(folder).filter(|file| file.is_busy() && !file.writing) else { return };
        file.writing = true;
        let (folder, disk) = (folder.to_owned(), Arc::clone(&file.disk));
        self.tasks.blocking(move || Answer::Written { result: disk.write(&folder), folder });
    }

    fn has_read(&mut self, folder: &Path, result: Result<DiskText, String>, trusted: bool, decisions: u64) {
        let Some(file) = self.files.get_mut(folder) else { return };
        if decisions == self.decisions {
            file.trusted = trusted;
        }
        // What is being written is newer. When the file changed as well, the writing says so.
        if !file.is_busy() {
            file.is_read = result.is_ok();
            file.disk.was_read(result.as_ref().ok().map(|read| read.form));
            match result {
                Ok(read) => file.text = read.text,
                Err(why) => {
                    file.text.clear();
                    self.told.push(format!("The settings in {} are not used: {why}", folder.display()));
                }
            }
        }
        self.show_folder();
    }

    fn has_written(&mut self, folder: &Path, result: Result<(), String>) {
        let Some(file) = self.files.get_mut(folder) else { return };
        file.writing = false;
        match result {
            Ok(()) => self.write(folder),
            Err(why) => {
                self.told.push(format!("The settings in {} were not changed: {why}", folder.display()));
                self.read(folder.to_owned());
            }
        }
        let current = self.folder.as_deref();
        self.files.retain(|folder, file| file.is_busy() || current == Some(folder.as_path()));
    }

    /// Trust that was taken away ends at once; given trust counts after the folder was looked up.
    fn look_at_trust(&mut self) {
        let decided = Some(self.trust.as_ref().map(|trust| trust.all()).unwrap_or_default());
        if self.decided == decided {
            return;
        }
        self.decided = decided;
        self.decisions += 1;
        self.files.values_mut().for_each(|file| file.trusted = false);
        self.show_folder();
        self.folder_changed();
    }

    // What models propose.

    /// Asks the backend for the proposals. A sign-in does it by itself.
    pub fn look_for_proposals(&self) {
        let Some(backend) = self.backend.clone() else { return };
        let sign_in = self.sign_in;
        self.tasks.online(async move { Answer::Proposals { sign_in, result: backend.proposals().await } });
    }

    /// What waits for an answer of the person, oldest first.
    pub fn proposals(&self) -> &[Proposal] {
        &self.proposals
    }

    /// Makes the proposed change for the person or for the workspace.
    pub fn accept(&mut self, id: &str, level: Level, by: By, now: Instant) -> Result<(), String> {
        let at = self.proposal(id, by)?;
        let target = self.settings.target(level).ok_or("A proposal is accepted for you, or for the workspace you are in.")?;
        self.saving.change(self.proposals[at].accepted(target), &mut self.settings, now)?;
        self.accepted.push(self.proposals.remove(at));
        self.saving.save_now(now);
        Ok(())
    }

    pub fn decline(&mut self, id: &str, by: By) -> Result<(), String> {
        let at = self.proposal(id, by)?;
        let proposal = self.proposals.remove(at);
        self.take_away(proposal);
        Ok(())
    }

    fn proposal(&self, id: &str, by: By) -> Result<usize, String> {
        only_a_person(by)?;
        let at = self.proposals.iter().position(|proposal| proposal.id == id);
        at.ok_or_else(|| "This proposal is not there any more.".to_owned())
    }

    fn take_away(&self, proposal: Proposal) {
        let Some(backend) = self.backend.clone() else { return };
        let sign_in = self.sign_in;
        self.tasks.online(async move {
            let result = backend.take_away(&proposal).await;
            Answer::TakenAway { sign_in, proposal, result }
        });
    }

    // What came in.

    /// Takes in what came, keeps what changed and makes the options anew. Without news it costs next to nothing.
    pub fn update(&mut self, now: Instant) -> Update {
        self.look_at_trust();
        let mut kept = Vec::new();
        while let Ok(answer) = self.answers.try_recv() {
            match answer {
                Answer::Kept { sign_in, answer } if sign_in == self.sign_in => kept.push(answer),
                Answer::Kept { answer, .. } => kept.push(of_an_ended_session(answer)),
                Answer::Proposals { sign_in, result } if sign_in == self.sign_in => match result {
                    Ok(found) => {
                        let is_new = |proposal: &Proposal| self.accepted.iter().all(|accepted| accepted.id != proposal.id);
                        self.proposals = found.into_iter().filter(is_new).collect();
                    }
                    Err(failure) => self.told.push(format!("What models propose cannot be shown: {}", reason(failure))),
                },
                Answer::TakenAway { sign_in, proposal, result: Err(failure) } if sign_in == self.sign_in => {
                    self.told.push(format!("The proposal about {} is still there: {}", proposal.change.key, reason(failure)));
                    self.look_for_proposals();
                }
                Answer::Proposals { .. } | Answer::TakenAway { .. } => {}
                Answer::Read { folder, result, trusted, decisions } => self.has_read(&folder, result, trusted, decisions),
                Answer::Written { folder, result } => self.has_written(&folder, result),
                Answer::Stored { saving, account } => self.saving.finished(saving, account, &mut self.settings, now),
            }
        }
        let asked = self.saving.update(now, kept, &mut self.settings);
        if let Some(backend) = &self.backend {
            for request in asked.requests {
                let (backend, sign_in) = (backend.clone(), self.sign_in);
                self.tasks.online(async move { Answer::Kept { sign_in, answer: backend.run(request).await } });
            }
        }
        self.finish_accepted();
        Update { wake: asked.wake, options: self.new_options() }
    }

    fn finish_accepted(&mut self) {
        let lost = self.saving.take_lost();
        if !lost.is_empty() {
            self.told.extend(lost);
            // The change of a proposal can be among them, so the person is asked again.
            self.accepted.clear();
            self.look_for_proposals();
        }
        if !self.saving.has_unsaved() {
            for proposal in std::mem::take(&mut self.accepted) {
                self.take_away(proposal);
            }
        }
    }

    fn new_options(&mut self) -> Option<Arc<Options>> {
        let revision = self.settings.revision();
        if self.made_from.replace(revision) == Some(revision) {
            return None;
        }
        match Options::read(&self.settings) {
            Ok(options) => {
                self.options = Arc::new(options);
                Some(self.options())
            }
            Err(why) => {
                self.told.push(why);
                None
            }
        }
    }
}

/// The same person signed in again meanwhile, so a refusal says nothing about the sign-in of now.
fn of_an_ended_session(answer: Kept) -> Kept {
    fn again<T>(result: Result<T, Failure>) -> Result<T, Failure> {
        result.map_err(|failure| match failure {
            Failure::Refused(_) => Failure::Unavailable("The sign-in was renewed.".to_owned()),
            failure => failure,
        })
    }
    match answer {
        Kept::Loaded { session, result } => Kept::Loaded { session, result: again(result) },
        Kept::Saved { session, result } => Kept::Saved { session, result: again(result) },
    }
}
