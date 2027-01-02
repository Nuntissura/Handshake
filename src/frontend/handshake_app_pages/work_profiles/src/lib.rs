//! Settings > Work profiles: a person makes work profiles for the open workspace and chooses one. Nothing is made or
//! chosen by the program, and a model can only look.

mod calls;
mod kept;

use std::sync::mpsc;

use chrono::{SecondsFormat, Utc};
use handshake_page_view::{Act, Actor, Block, Button, Card, Choice, Field, Look, Page, PartWaker, Words};
use tokio::runtime::Handle;

pub use calls::Access;
use kept::{Kept, Limits, Profile, Registry, Route, Selection};

const MESSAGE: &str = "settings.work-profiles.message";
const AGAIN: &str = "settings.work-profiles.again";
const NAME: &str = "settings.work-profiles.new.name";
const ROLE: &str = "settings.work-profiles.new.role";
const WHERE: &str = "settings.work-profiles.new.where";
const MODEL: &str = "settings.work-profiles.new.model";
const KNOWN: &str = "settings.work-profiles.new.known.";
const RIGHTS: &str = "settings.work-profiles.new.rights";
const STEPS: &str = "settings.work-profiles.new.steps";
const PARALLEL: &str = "settings.work-profiles.new.parallel";
const NETWORK: &str = "settings.work-profiles.new.network";
const MAKE: &str = "settings.work-profiles.new.make";
const PROFILE: &str = "settings.work-profiles.profile.";

const CHOOSE: &str = "Choose\u{2026}";
/// The two places that the backend knows for a model.
const PLACES: [(&str, &str); 2] =
    [("local_runtime", "On this computer"), ("openai_compat", "At a service with the interface of OpenAI")];
/// Profiles of rights of the backend (`handshake_core::capabilities`) for work in a workspace.
const RIGHTS_OF: [(&str, &str); 3] = [
    ("Analyst", "Analyst: read and summarize"),
    ("Coder", "Coder: read, write and run programs"),
    ("Operator", "Operator: read, write and manage memory"),
];
const MOST_STEPS: usize = 10;

/// What the person filled in. A choice of 0: nothing chosen yet.
#[derive(Clone, Default)]
struct Draft {
    name: String,
    role: String,
    place: usize,
    model: String,
    rights: usize,
    steps: usize,
    parallel: bool,
    network: bool,
}

enum Answer {
    Read(Result<Kept, String>),
    Stored(Result<(), String>, Result<Kept, String>),
}

pub struct WorkProfilesPage {
    access: Box<dyn Fn() -> Option<Access>>,
    runtime: Handle,
    waker: Option<PartWaker>,
    sender: mpsc::Sender<(u64, Answer)>,
    answers: mpsc::Receiver<(u64, Answer)>,
    /// Counts the sign-ins and workspaces: an answer for an earlier one is dropped.
    turn: u64,
    /// The sign-in and the workspace of what is shown.
    of: Option<Access>,
    kept: Option<Kept>,
    busy: bool,
    message: Option<Words>,
    draft: Draft,
}

impl WorkProfilesPage {
    /// `access` is the sign-in of the person with the open workspace.
    pub fn new(access: Box<dyn Fn() -> Option<Access>>, runtime: Handle) -> Self {
        let (sender, answers) = mpsc::channel();
        Self {
            access,
            runtime,
            waker: None,
            sender,
            answers,
            turn: 0,
            of: None,
            kept: None,
            busy: false,
            message: None,
            draft: Draft::default(),
        }
    }

    fn follow(&mut self) {
        let now = (self.access)();
        let same = match (&self.of, &now) {
            (Some(before), Some(now)) => std::sync::Arc::ptr_eq(&before.0, &now.0) && before.1 == now.1,
            (None, None) => true,
            _ => false,
        };
        if !same {
            self.turn += 1;
            (self.of, self.kept, self.message, self.busy) = (now, None, None, false);
            self.draft = Draft::default();
            self.read();
        }
    }

    fn read(&mut self) {
        let Some(access) = self.of.clone() else { return };
        self.ask(async move { Answer::Read(calls::read(&access).await) });
    }

    fn ask(&mut self, work: impl std::future::Future<Output = Answer> + Send + 'static) {
        let (turn, sender, waker) = (self.turn, self.sender.clone(), self.waker.clone());
        self.busy = true;
        self.runtime.spawn(async move {
            let _ = sender.send((turn, work.await));
            if let Some(waker) = waker {
                waker.wake();
            }
        });
    }

    /// Stores this list with its chosen profile, and the role in which that is used.
    fn store(&mut self, registry: Registry, role: String) -> Result<(), String> {
        let (Some(access), Some(kept)) = (self.of.clone(), &self.kept) else {
            return Err("Wait until the work profiles are read.".to_owned());
        };
        let chosen = registry.profiles.iter().find(|profile| profile.profile_id == registry.selected_profile_id);
        let selection = Selection {
            profile_id: registry.selected_profile_id.clone(),
            profile_version: chosen.ok_or("This work profile is gone.")?.profile_version,
            role_id: role,
            registry_revision: 0,
        };
        let seen = (kept.registry_revision, kept.selection_revision);
        self.message = None;
        self.ask(async move {
            let stored = calls::store(&access, &registry, selection, seen).await;
            Answer::Stored(stored, calls::read(&access).await)
        });
        Ok(())
    }

    fn make(&mut self) -> Result<(), String> {
        if let Some(missing) = self.missing() {
            return Err(missing.to_owned());
        }
        let draft = &self.draft;
        let role = draft.role.trim().to_owned();
        let profile = Profile {
            profile_id: format!("work-profile-{}", uuid::Uuid::now_v7()),
            profile_version: 1,
            profile_id_is_immutable: true,
            display_name: draft.name.trim().to_owned(),
            role_routes: vec![Route {
                role_id: role.clone(),
                model_ref: draft.model.trim().to_owned(),
                provider_ref: PLACES[draft.place - 1].0.to_owned(),
                capability_profile_ref: RIGHTS_OF[draft.rights - 1].0.to_owned(),
            }],
            autonomy: Limits {
                max_auto_actions: u8::try_from(draft.steps - 1).map_err(|error| error.to_string())?,
                requires_operator_approval_for_promotion: true,
                allow_parallel_agents: draft.parallel,
                allow_network: draft.network,
            },
            created_at_utc: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        };
        let registry = match self.kept.as_ref().and_then(|kept| kept.registry.clone()) {
            Some(mut registry) => {
                registry.selected_profile_id.clone_from(&profile.profile_id);
                registry.profiles.push(profile);
                registry
            }
            None => Registry::with(profile),
        };
        self.store(registry, role)
    }

    /// The first thing that the person has not filled in.
    fn missing(&self) -> Option<&'static str> {
        let draft = &self.draft;
        let missing = [
            (draft.name.trim().is_empty(), "Give it a name."),
            (draft.role.trim().is_empty(), "Say for which role it is."),
            (draft.place == 0, "Choose where the model runs."),
            (draft.model.trim().is_empty(), "Name the model."),
            (draft.rights == 0, "Choose what the role may do."),
            (draft.steps == 0, "Choose how many steps it may do by itself."),
        ];
        missing.into_iter().find_map(|(is_missing, text)| is_missing.then_some(text))
    }

    /// A button of a profile is `<number of the profile>.<number of the role>`.
    fn choose(&mut self, button: &str) -> Result<(), String> {
        let registry = self.kept.as_ref().and_then(|kept| kept.registry.clone());
        let mut registry = registry.ok_or("Wait until the work profiles are read.")?;
        let found = button.split_once('.').and_then(|(profile, role)| {
            let profile = registry.profiles.get(profile.parse::<usize>().ok()?)?;
            Some((profile.profile_id.clone(), profile.role_routes.get(role.parse::<usize>().ok()?)?.role_id.clone()))
        });
        let (profile, role) = found.ok_or("This work profile is gone.")?;
        registry.selected_profile_id = profile;
        self.store(registry, role)
    }

    fn profiles(&self, kept: &Kept, blocks: &mut Vec<Block>) {
        let chosen = kept.chosen();
        blocks.push(heading("Work profiles of this workspace"));
        let Some(registry) = &kept.registry else {
            return blocks.push(text("There is none yet. Make the first one below.", Look::Normal));
        };
        if chosen.is_none() {
            blocks.push(text("None of them is chosen, or the choice does not fit this list any more. Choose one.", Look::Bad));
        }
        for (number, profile) in registry.profiles.iter().enumerate() {
            let role = chosen.filter(|(one, _)| one.profile_id == profile.profile_id).map(|(_, role)| role);
            let state = role.map(|role| format!("chosen, as {role}"));
            let limits = &profile.autonomy;
            let may = format!(
                "Steps by itself: {}. Models beside each other: {}. Network: {}.",
                limits.max_auto_actions,
                yes(limits.allow_parallel_agents),
                yes(limits.allow_network)
            );
            let mut inside = vec![Block::Line(
                vec![Words::new(&profile.display_name, Look::Strong)],
                state.as_ref().map(|state| Words::new(state, Look::Good)),
            )];
            inside.extend(profile.role_routes.iter().map(|route| {
                let place = PLACES.iter().find(|(id, _)| *id == route.provider_ref).map_or(route.provider_ref.as_str(), |(_, name)| name);
                text(format!("{}: {} ({place}), rights {}", route.role_id, route.model_ref, route.capability_profile_ref), Look::Normal)
            }));
            inside.push(text(&may, Look::Small));
            let others = profile.role_routes.iter().enumerate().filter(|(_, route)| role != Some(&route.role_id));
            let buttons: Vec<_> = others
                .map(|(at, route)| Button {
                    name: format!("Use {} as {}", profile.display_name, route.role_id),
                    ..self.button(format!("{PROFILE}{number}.{at}"), &format!("Use as {}", route.role_id), None)
                })
                .collect();
            if !buttons.is_empty() {
                inside.push(Block::Buttons(buttons));
            }
            blocks.push(Block::Card(Card {
                id: format!("{PROFILE}{number}"),
                name: profile.display_name.clone(),
                value: state.unwrap_or_else(|| "not chosen".to_owned()),
                blocks: inside,
            }));
        }
    }

    fn form(&self, kept: &Kept, blocks: &mut Vec<Block>) {
        let draft = &self.draft;
        blocks.push(heading("Make a work profile"));
        blocks.push(field(NAME, "Name", &draft.name, "How you want to call it"));
        blocks.push(field(ROLE, "Role", &draft.role, "Whose work it is for, for example coder"));
        blocks.push(text("Where the model runs", Look::Normal));
        blocks.push(choice(WHERE, "Where the model runs", PLACES.iter().map(|(_, name)| (*name).to_owned()), draft.place));
        blocks.push(field(MODEL, "Model", &draft.model, "The id of its engine profile, or its name at the service"));
        if !kept.models.is_empty() {
            blocks.push(text("Engine profiles of this workspace:", Look::Small));
            let known = kept.models.iter().enumerate();
            blocks.push(Block::Buttons(known.map(|(number, model)| self.button(format!("{KNOWN}{number}"), model, None)).collect()));
        }
        blocks.push(text("What the role may do", Look::Normal));
        blocks.push(choice(RIGHTS, "What the role may do", RIGHTS_OF.iter().map(|(_, name)| (*name).to_owned()), draft.rights));
        blocks.push(text("Steps that it may do without asking you", Look::Normal));
        let steps = (0..=MOST_STEPS).map(|steps| steps.to_string());
        blocks.push(choice(STEPS, "Steps that it may do without asking you", steps, draft.steps));
        let switch = |id: &str, name: &str, on| Block::Switch { id: id.to_owned(), name: name.to_owned(), on };
        blocks.push(switch(PARALLEL, "Models may work beside each other", draft.parallel));
        blocks.push(switch(NETWORK, "It may use the network", draft.network));
        blocks.push(text("Work is never taken over without your yes.", Look::Small));
        blocks.push(Block::Buttons(vec![self.button(MAKE.to_owned(), "Make and use this work profile", self.missing())]));
    }

    fn button(&self, id: String, label: &str, wait: Option<&str>) -> Button {
        let wait = if self.busy { Some("Handshake is busy with the work profiles.") } else { wait };
        Button { id, label: label.to_owned(), name: label.to_owned(), ask: None, disabled: wait.map(str::to_owned), on: None }
    }
}

impl Page for WorkProfilesPage {
    fn started(&mut self, waker: PartWaker) {
        self.waker = Some(waker);
        self.follow();
    }

    fn blocks(&self) -> Vec<Block> {
        let mut blocks = vec![
            heading("Work profiles"),
            text(
                "A work profile says which model does the work of a role in this workspace, and what it may do. Your own settings are under Profiles.",
                Look::Normal,
            ),
            text(
                "The crash watcher needs one too. It takes the profile that was chosen when Handshake started: after the first choice, close Handshake and start it again.",
                Look::Normal,
            ),
        ];
        let message = match (&self.message, &self.kept) {
            (Some(message), _) => message.clone(),
            _ if self.of.is_none() => Words::new("Sign in and open a workspace first.", Look::Quiet),
            _ if self.busy => Words::new("One moment.", Look::Busy),
            _ => Words::new("", Look::Quiet),
        };
        blocks.push(Block::Message { id: MESSAGE.to_owned(), words: message });
        match &self.kept {
            Some(kept) => {
                self.profiles(kept, &mut blocks);
                self.form(kept, &mut blocks);
            }
            None if self.of.is_some() => blocks.push(Block::Buttons(vec![self.button(AGAIN.to_owned(), "Read them again", None)])),
            None => {}
        }
        blocks
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        if let Act::Press(id) = &act {
            if id == AGAIN {
                if !self.busy {
                    self.message = None;
                    self.read();
                }
                return Ok(());
            }
        }
        if by == Actor::Model {
            return Err("Only a person makes and chooses work profiles.".to_owned());
        }
        let draft = &mut self.draft;
        match act {
            Act::Press(_) if self.busy => return Err("Handshake is busy with the work profiles.".to_owned()),
            Act::Press(id) if id == MAKE => return self.make(),
            Act::Press(id) => {
                if let Some(button) = id.strip_prefix(PROFILE) {
                    return self.choose(button);
                }
                let known = id.strip_prefix(KNOWN).and_then(|number| number.parse::<usize>().ok());
                let model = known.and_then(|number| self.kept.as_ref()?.models.get(number));
                if let Some(model) = model {
                    draft.model.clone_from(model);
                }
            }
            Act::Type(id, text) => match id.as_str() {
                NAME => draft.name = text,
                ROLE => draft.role = text,
                MODEL => draft.model = text,
                _ => {}
            },
            Act::Choose(id, option) => match id.as_str() {
                WHERE if option <= PLACES.len() => draft.place = option,
                RIGHTS if option <= RIGHTS_OF.len() => draft.rights = option,
                STEPS if option <= MOST_STEPS + 1 => draft.steps = option,
                _ => {}
            },
            Act::Switch(id, on) => match id.as_str() {
                PARALLEL => draft.parallel = on,
                NETWORK => draft.network = on,
                _ => {}
            },
            _ => {}
        }
        Ok(())
    }

    fn update(&mut self) {
        self.follow();
        while let Ok((turn, answer)) = self.answers.try_recv() {
            if turn != self.turn {
                continue;
            }
            self.busy = false;
            let read = match answer {
                Answer::Read(read) => read,
                Answer::Stored(stored, read) => {
                    self.message = Some(match stored {
                        Ok(()) => {
                            self.draft = Draft::default();
                            Words::new("Stored. Close Handshake and start it again: then the crash watcher works with this choice.", Look::Good)
                        }
                        Err(why) => Words::new(why, Look::Bad),
                    });
                    read
                }
            };
            match read {
                Ok(kept) => self.kept = Some(kept),
                Err(why) => {
                    self.kept = None;
                    self.message = Some(Words::new(format!("The work profiles could not be read: {why}"), Look::Bad));
                }
            }
        }
    }

    fn person_left(&mut self) {
        self.turn += 1;
        (self.of, self.kept, self.message, self.busy) = (None, None, None, false);
        self.draft = Draft::default();
    }
}

fn heading(words: &str) -> Block {
    Block::Heading(Words::new(words, Look::Strong))
}

fn text(words: impl Into<String>, look: Look) -> Block {
    Block::Text(Words::new(words, look))
}

fn yes(on: bool) -> &'static str {
    if on { "yes" } else { "no" }
}

fn field(id: &str, name: &str, value: &str, hint: &str) -> Block {
    Block::Field(Field { id: id.to_owned(), name: name.to_owned(), value: value.to_owned(), hint: hint.to_owned(), error: None })
}

/// The first option says that nothing is chosen.
fn choice(id: &str, name: &str, options: impl Iterator<Item = String>, chosen: usize) -> Block {
    let options = std::iter::once(CHOOSE.to_owned()).chain(options).collect();
    Block::Choice(Choice { id: id.to_owned(), name: name.to_owned(), options, chosen })
}
