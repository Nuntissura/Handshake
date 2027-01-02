//! Settings > Notes > Dependencies.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use handshake_page_view::{Act, Actor, Ask, Bar, Block, Button, Card, Look, Page, PartWaker, Words};
use handshake_settings_dependencies_page::{self as data, Action, Dependencies, Row, Tone};
use tokio::runtime::Handle;

const DETAILS: &str = ".details";

/// Gives the folders that are open now.
pub type Opened = Box<dyn Fn() -> Vec<PathBuf>>;

pub struct DependenciesPage {
    dependencies: Dependencies,
    opened: Opened,
    waker: Arc<OnceLock<PartWaker>>,
    /// The rows that show where the downloads come from.
    open: BTreeSet<String>,
    changed: Box<dyn FnMut()>,
}

impl DependenciesPage {
    /// A program in a folder that `opened` gives is never used. `changed` is called when programs
    /// were added or removed: then the language servers have to be looked for again.
    pub fn new(runtime: Handle, opened: Opened, changed: Box<dyn FnMut()>) -> Self {
        let waker: Arc<OnceLock<PartWaker>> = Arc::default();
        let wakes = waker.clone();
        // Before the first drawing there is no need to ask for one.
        let wake = Arc::new(move || {
            if let Some(waker) = wakes.get() {
                waker.wake();
            }
        });
        let dependencies = Dependencies::new(runtime, wake, opened());
        Self { dependencies, opened, waker, open: BTreeSet::new(), changed }
    }

    fn card(&self, row: Row) -> Block {
        let look = match row.tone {
            Tone::Good => Look::Good,
            Tone::Quiet => Look::Quiet,
            Tone::Busy => Look::Busy,
            Tone::Bad => Look::Bad,
        };
        let text = |words: String, look| Block::Text(Words::new(words, look));
        let version = row.used_version.as_deref().unwrap_or(row.version);
        let title = vec![Words::new(row.name, Look::Strong), Words::new(version, Look::Quiet)];
        let mut blocks = vec![Block::Line(title, Some(Words::new(row.state, look))), text(row.purpose.to_owned(), Look::Normal)];
        if !row.needed_for.is_empty() {
            blocks.push(text(format!("Needed for: {}", row.needed_for.join(", ")), Look::Small));
        }
        blocks.push(text(format!("Download: {}. Licence: {}.", row.size, row.licence), Look::Small));
        if let Some(place) = &row.place {
            blocks.push(text(place.display().to_string(), Look::Code));
        }
        if let Some(note) = &row.note {
            blocks.push(text(note.clone(), Look::Quiet));
        }
        if let Some(bar) = row.progress {
            let part = if bar.of == 0 { 0.0 } else { bar.bytes as f32 / bar.of as f32 };
            blocks.push(Block::Bar(Bar { id: bar.id, name: bar.name, text: bar.text, part }));
        }
        let open = self.open.contains(&row.id);
        if open {
            blocks.push(text(format!("Version in the list of Handshake: {}", row.version), Look::Small));
            blocks.push(text(format!("Home: {}", row.home), Look::Small));
            for (from, sum) in &row.downloads {
                blocks.push(text(format!("{from}\n{sum}"), Look::Small));
            }
        }
        let mut buttons: Vec<Button> = row.buttons.into_iter().map(button).collect();
        buttons.push(Button {
            id: format!("{}{DETAILS}", row.id),
            label: "Details".to_owned(),
            name: format!("Details of {}", row.name),
            ask: None,
            disabled: None,
            on: Some(open),
        });
        blocks.push(Block::Buttons(buttons));
        let note = row.note.map(|note| format!(", {note}")).unwrap_or_default();
        let value = format!("{version}, {}, {}, {}{note}", row.state, row.size, row.licence);
        Block::Card(Card { id: row.id, name: row.name.to_owned(), value, blocks })
    }

    fn action(&self, id: &str) -> Option<Action> {
        let page = self.dependencies.page();
        let rows = page.groups.into_iter().flat_map(|group| group.rows).flat_map(|row| row.buttons);
        page.buttons.into_iter().chain(rows).find(|button| button.id == id).map(|button| button.action)
    }
}

fn button(button: data::Button) -> Button {
    let ask = match &button.action {
        Action::ChooseFile(_) => Some(Ask::Text {
            question: "Which program should Handshake use? Type or paste the full path of the program file.".to_owned(),
            hint: "The path of the program file".to_owned(),
        }),
        _ => button.ask.map(Ask::Yes),
    };
    Button {
        id: button.id,
        label: button.label.to_owned(),
        name: button.name,
        ask,
        disabled: button.disabled.map(str::to_owned),
        on: None,
    }
}

impl Page for DependenciesPage {
    fn started(&mut self, waker: PartWaker) {
        // It is called once.
        let _ = self.waker.set(waker);
    }

    fn blocks(&self) -> Vec<Block> {
        let page = self.dependencies.page();
        let mut blocks = vec![
            Block::Heading(Words::new(page.name, Look::Normal)),
            Block::Message { id: format!("{}.summary", page.id), words: Words::new(page.summary, Look::Normal) },
            Block::Buttons(page.buttons.into_iter().map(button).collect()),
        ];
        for group in page.groups {
            blocks.push(Block::Heading(Words::new(group.name, Look::Quiet)));
            blocks.extend(group.rows.into_iter().map(|row| self.card(row)));
        }
        blocks
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        match act {
            Act::Press(id) => match id.strip_suffix(DETAILS) {
                Some(row) => {
                    if !self.open.remove(row) {
                        self.open.insert(row.to_owned());
                    }
                    Ok(())
                }
                // The button can be gone since it was drawn.
                None => self.action(&id).map_or(Ok(()), |action| self.dependencies.press(action, by)),
            },
            Act::Type(id, path) => {
                let Some(Action::ChooseFile(item)) = self.action(&id) else { return Ok(()) };
                // Windows copies a path between quotes.
                let path = PathBuf::from(path.trim().trim_matches('"'));
                if !path.is_absolute() {
                    return Err("Give the full path of the program file, with the drive.".to_owned());
                }
                self.dependencies.press(Action::UseOwn(item, path), by)
            }
            _ => Ok(()),
        }
    }

    fn update(&mut self) {
        self.dependencies.opened((self.opened)());
        if self.dependencies.update() {
            (self.changed)();
        }
    }
}
