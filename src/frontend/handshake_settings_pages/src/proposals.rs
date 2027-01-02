//! Settings > Proposals: what models want changed.

use std::time::Instant;

use handshake_app_state_settings_host::{SettingsHost, Shared};
use handshake_page_view::{Act, Actor, Ask, Block, Card, Look, Page, Words};
use handshake_settings_registry::Level;
use handshake_settings_values::Proposal;
use serde_json::Value;

use crate::parts::{by, button, not_loaded, text};

const MESSAGE: &str = "settings.proposals.message";
const AGAIN: &str = "settings.proposals.again";
const LOOK: &str = "settings.proposals.look";
const ONE: &str = "settings.proposals.";
const FOR_ME: &str = ".for-me";
const FOR_WORKSPACE: &str = ".for-workspace";
const DECLINE: &str = ".decline";

/// What models want changed in the settings. A person accepts it, everywhere or for the workspace, or declines it.
pub struct ProposalsPage {
    host: Shared,
}

impl ProposalsPage {
    pub fn new(host: Shared) -> Self {
        host.borrow().look_for_proposals();
        Self { host }
    }
}

fn card(host: &SettingsHost, proposal: &Proposal) -> Block {
    let settings = host.settings();
    let wanted = &proposal.change;
    let setting = settings.registry().get(&wanted.key);
    let name = setting.map_or(wanted.key.as_str(), |setting| setting.name);
    let id = format!("{ONE}{}", proposal.id);
    let language = wanted.language.as_ref().map(|language| format!(" for {language}")).unwrap_or_default();
    let now = settings.found(&wanted.key, wanted.language.as_deref()).map(|found| found.value);
    let new = wanted.value.as_ref().or(setting.map(|setting| &setting.start));
    let words = |value: Option<&Value>| value.map_or_else(|| "nothing".to_owned(), ToString::to_string);
    let change = format!("From {} to {}", words(now.as_ref()), words(new));
    let mut blocks = vec![
        Block::Line(vec![Words::new(format!("{name}{language}"), Look::Strong)], Some(Words::new(&wanted.key, Look::Code))),
        text(&change, Look::Normal),
        text(format!("{} says: {}", proposal.by, proposal.reason), Look::Quiet),
    ];
    let mut buttons = Vec::new();
    match setting {
        None => blocks.push(text("Handshake has no such setting.", Look::Bad)),
        Some(setting) => {
            let ask = setting.danger.map(|danger| Ask::Yes(format!("{danger} Accept this change?")));
            blocks.extend(setting.danger.map(|danger| text(danger, Look::Bad)));
            buttons.push(button(format!("{id}{FOR_ME}"), "Accept for me", format!("Change {name} everywhere"), ask.clone()));
            if setting.up_to >= Level::Workspace && settings.target(Level::Workspace).is_some() {
                let for_workspace = format!("Change {name} in this workspace");
                buttons.push(button(format!("{id}{FOR_WORKSPACE}"), "Accept for this workspace", for_workspace, ask));
            }
        }
    }
    buttons.push(button(format!("{id}{DECLINE}"), "Decline", format!("Decline the change of {name}"), None));
    blocks.push(Block::Buttons(buttons));
    let value = format!("{change}. {} says: {}", proposal.by, proposal.reason);
    Block::Card(Card { id, name: name.to_owned(), value, blocks })
}

impl Page for ProposalsPage {
    fn blocks(&self) -> Vec<Block> {
        let mut blocks = vec![
            Block::Heading(Words::new("Proposals of models", Look::Normal)),
            text("A model changes no settings. What it wants changed waits here for you.", Look::Quiet),
        ];
        let host = self.host.borrow();
        if let Some(instead) = not_loaded(&host, MESSAGE, AGAIN) {
            blocks.extend(instead);
            return blocks;
        }
        let look = button(LOOK.to_owned(), "Look again", "Look for new proposals".to_owned(), None);
        blocks.push(Block::Buttons(vec![look]));
        if host.proposals().is_empty() {
            blocks.push(text("Nothing waits for you.", Look::Quiet));
        }
        blocks.extend(host.proposals().iter().map(|proposal| card(&host, proposal)));
        blocks
    }

    fn act(&mut self, act: Act, actor: Actor) -> Result<(), String> {
        let Act::Press(id) = act else { return Ok(()) };
        let mut host = self.host.borrow_mut();
        if id == LOOK {
            host.look_for_proposals();
            return Ok(());
        }
        if id == AGAIN {
            host.try_again(Instant::now());
            return Ok(());
        }
        let Some(rest) = id.strip_prefix(ONE) else { return Ok(()) };
        let (by, now) = (by(actor), Instant::now());
        if let Some(id) = rest.strip_suffix(FOR_ME) {
            host.accept(id, Level::Person, by, now)
        } else if let Some(id) = rest.strip_suffix(FOR_WORKSPACE) {
            host.accept(id, Level::Workspace, by, now)
        } else if let Some(id) = rest.strip_suffix(DECLINE) {
            host.decline(id, by)
        } else {
            Ok(())
        }
    }
}
