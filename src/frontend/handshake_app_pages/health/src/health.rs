use std::time::{SystemTime, UNIX_EPOCH};

use handshake_app_state_debug_export::{DebugFile, LEFT_OUT};
use handshake_app_state_health::{Level, Page as Health, Program, State};
use handshake_page_view::{Act, Actor, Block, Button, Card, Look, OpenTarget, Page, PartWaker, Wish, Words};

use crate::Host;

const ID: &str = "settings.updates-and-safety.health";
const LOOK: &str = "settings.updates-and-safety.health.look";
const SAVE: &str = "settings.updates-and-safety.health.save";
const PROGRAM: &str = "settings.updates-and-safety.health.program.";
/// The newest of the events and of the log lines; the debug file holds all that were read.
const SHOWN: usize = 30;

/// Health, recent events, the last log lines, and the debug file.
pub struct HealthPage {
    host: Box<dyn Host>,
    health: Option<Health>,
    looking: bool,
    saving: bool,
    /// How the last saving ended.
    saved: Option<Words>,
    /// What was left out of the file that was made last.
    left_out: Vec<String>,
    /// The program to show on the page Dependencies.
    program: Option<String>,
}

impl HealthPage {
    pub fn new(host: Box<dyn Host>) -> Self {
        let left_out = LEFT_OUT.iter().map(|text| (*text).to_owned()).collect();
        Self { host, health: None, looking: false, saving: false, saved: None, left_out, program: None }
    }

    fn save(&mut self) -> Result<(), String> {
        let Some(health) = &self.health else { return Err("Wait until Handshake has looked.".to_owned()) };
        let seconds = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs());
        let file = DebugFile::new(self.host.app(), health, &self.host.settings(), seconds);
        self.left_out = file.left_out().to_vec();
        (self.saving, self.saved) = (true, None);
        self.host.save(file);
        Ok(())
    }
}

impl Page for HealthPage {
    fn started(&mut self, waker: PartWaker) {
        self.host.started(waker);
        self.looking = true;
        self.host.look();
    }

    fn blocks(&self) -> Vec<Block> {
        let mut blocks = vec![heading("Health")];
        if let Some(health) = &self.health {
            blocks.push(Block::Message { id: format!("{ID}.summary"), words: summary(health) });
            for line in &health.lines {
                let mut inside = vec![Block::Line(vec![words(line.name, Look::Strong)], Some(words(line.text, look(line.state))))];
                inside.extend(line.advice.map(|advice| Block::Text(words(advice, Look::Normal))));
                blocks.push(Block::Card(Card {
                    id: format!("{ID}.{}", line.name.to_lowercase().replace(' ', "-")),
                    name: line.name.to_owned(),
                    value: [Some(line.text), line.advice].into_iter().flatten().collect::<Vec<_>>().join(". "),
                    blocks: inside,
                }));
            }
            blocks.extend(health.programs.iter().map(|program| card(program, PROGRAM)));
        } else {
            blocks.push(Block::Message { id: format!("{ID}.summary"), words: words("Looking how Handshake is doing.", Look::Busy) });
        }
        blocks.push(Block::Buttons(vec![Button {
            disabled: self.looking.then(|| "Handshake is looking already.".to_owned()),
            ..button(LOOK, "Look again")
        }]));
        blocks.push(heading("Debug file"));
        blocks.push(Block::Text(words(
            "A file to hand over when something is wrong. It holds this page and settings that are a switch, a number or a fixed word.",
            Look::Normal,
        )));
        blocks.push(Block::Text(words("It leaves out:", Look::Normal)));
        blocks.extend(self.left_out.iter().map(|text| Block::Text(words(&format!("\u{2022} {text}"), Look::Small))));
        let wait = if self.saving {
            Some("The file is being saved.")
        } else if self.health.is_none() {
            Some("Wait until Handshake has looked.")
        } else {
            None
        };
        blocks.push(Block::Buttons(vec![Button {
            disabled: wait.map(str::to_owned),
            ..button(SAVE, "Save the debug file\u{2026}")
        }]));
        let saved = self.saved.clone().unwrap_or_else(|| words("", Look::Quiet));
        blocks.push(Block::Message { id: format!("{ID}.saved"), words: saved });
        if let Some(health) = &self.health {
            events(health, &mut blocks);
            log(health, &mut blocks);
        }
        blocks
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        let Act::Press(id) = act else { return Ok(()) };
        if id == LOOK && !self.looking {
            self.looking = true;
            self.host.look();
        } else if id == SAVE && !self.saving {
            if by == Actor::Model {
                return Err("Only a person can save the debug file.".to_owned());
            }
            self.save()?;
        } else if let Some(program) = id.strip_prefix(PROGRAM) {
            self.program = Some(program.to_owned());
        }
        Ok(())
    }

    fn update(&mut self) {
        if let Some(health) = self.host.found() {
            (self.health, self.looking) = (Some(health), false);
        }
        if let Some(saved) = self.host.saved() {
            self.saved = match saved {
                Ok(place) => place.map(|place| words(&format!("Saved as {}", place.display()), Look::Good)),
                Err(why) => Some(words(&why, Look::Bad)),
            };
            self.saving = false;
        }
    }

    fn wishes(&mut self) -> Vec<Wish> {
        self.program.take().map(show_program).into_iter().collect()
    }
}

fn summary(health: &Health) -> Words {
    if health.healthy() {
        words("Everything works.", Look::Good)
    } else if health.lines.iter().any(|line| line.state == State::Bad) {
        words("Something does not work. What you can do stands below.", Look::Bad)
    } else {
        words("Not everything is known yet.", Look::Busy)
    }
}

fn events(health: &Health, blocks: &mut Vec<Block>) {
    blocks.push(heading("Recent events"));
    let Some(recent) = &health.recent else {
        return blocks.push(Block::Text(words("They could not be read. Sign in and open a workspace to see them.", Look::Quiet)));
    };
    if recent.events.is_empty() {
        blocks.push(Block::Text(words("None.", Look::Quiet)));
    }
    for event in recent.events.iter().take(SHOWN) {
        blocks.push(Block::Line(vec![words(&event.time, Look::Code), words(&event.kind, Look::Normal)], Some(words(&event.by, Look::Quiet))));
    }
}

fn log(health: &Health, blocks: &mut Vec<Block>) {
    blocks.push(heading("Last lines of the log"));
    let Some(log) = &health.log else {
        return blocks.push(Block::Text(words("The log could not be read.", Look::Quiet)));
    };
    for line in log.lines.iter().rev().take(SHOWN) {
        let (level, look) = match line.level {
            Level::Error => ("error", Look::Bad),
            Level::Warning => ("warning", Look::Busy),
            Level::Info => ("info", Look::Quiet),
            Level::Detail => ("detail", Look::Quiet),
        };
        let mut left = vec![words(&line.time, Look::Code), words(level, look), words(line.message.unwrap_or(&line.part), Look::Normal)];
        left.extend(line.place.as_ref().map(|place| words(place, Look::Small)));
        blocks.push(Block::Line(left, None));
    }
    if log.messages_left_out > 0 {
        let text = format!("The text of {} messages is left out, because it can hold names or content.", log.messages_left_out);
        blocks.push(Block::Text(words(&text, Look::Quiet)));
    }
}

fn look(state: State) -> Look {
    match state {
        State::Good => Look::Good,
        State::Bad => Look::Bad,
        State::Unknown => Look::Quiet,
    }
}

/// A program that is not in order, with a button to where it can be fetched. `before` stands before its id.
pub fn card(program: &Program, before: &str) -> Block {
    use handshake_app_state_health::Wrong;
    let wrong = match program.wrong {
        Wrong::Missing => "is missing",
        Wrong::Damaged => "is damaged",
        Wrong::TooOld => "is too old",
    };
    let needed = format!("Without it these do not work: {}.", program.needed_for.join(", "));
    let mut blocks = vec![Block::Line(vec![words(program.name, Look::Strong)], Some(words(wrong, Look::Bad)))];
    blocks.push(Block::Text(words(&needed, Look::Normal)));
    blocks.extend(program.advice.map(|advice| Block::Text(words(advice, Look::Normal))));
    blocks.push(Block::Buttons(vec![Button {
        name: format!("Open {} in Dependencies", program.name),
        ..button(&format!("{before}{}", program.id), "Open Dependencies")
    }]));
    Block::Card(Card {
        id: format!("{before}{}.card", program.id),
        name: program.name.to_owned(),
        value: format!("{wrong}. {needed} {}", program.advice.unwrap_or_default()),
        blocks,
    })
}

/// Leads to a program on the page Settings > Notes > Dependencies.
pub fn show_program(id: String) -> Wish {
    Wish::Open(OpenTarget::Record { kind: "settings".to_owned(), id: format!("settings.notes.dependencies.{id}") })
}

pub fn heading(text: &str) -> Block {
    Block::Heading(words(text, Look::Strong))
}

pub fn words(text: &str, look: Look) -> Words {
    Words::new(text, look)
}

pub fn button(id: &str, label: &str) -> Button {
    Button { id: id.to_owned(), label: label.to_owned(), name: label.to_owned(), ask: None, disabled: None, on: None }
}
