use std::collections::HashSet;
use std::path::PathBuf;

use handshake_terminal_links::{address_target, at, FileLink, Target};
use handshake_terminal_profiles::{folder_on_this_computer, Shell as Kind};
use handshake_terminal_screen::{step, Hit, Place, Search};
use handshake_terminal_suggest::{suggest, Programs, Situation, Suggestion};

use crate::{Shell, Terminal, TerminalId, Terminals};

/// What a link leads to. Show it to the person before it is opened: the text of a link can say something else.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Goal {
    Web(String),
    /// Line and column count from 1.
    File {
        path: PathBuf,
        line: Option<u32>,
        column: Option<u32>,
    },
}

/// A link under the mouse, with the cells to underline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkHere {
    pub from: Place,
    pub to: Place,
    pub goal: Goal,
}

/// What is needed to make suggestions away from the drawing thread.
pub struct SuggestionJob {
    typed: String,
    shell: Kind,
    folder: Option<PathBuf>,
    earlier: Vec<String>,
}

impl SuggestionJob {
    /// Reads a folder. Drop the answer when the person has typed on since.
    pub fn run(&self, programs: &Programs, most: usize) -> Vec<Suggestion> {
        let now = Situation {
            typed: &self.typed,
            shell: self.shell,
            folder: self.folder.as_deref(),
            earlier: &self.earlier,
            programs,
        };
        suggest(&now, most)
    }
}

impl Terminals {
    /// The link at a cell, if it leads somewhere. A file has to exist.
    pub fn link_at(&self, id: TerminalId, place: Place) -> Option<LinkHere> {
        let terminal = self.open.get(&id)?;
        let (given, whole, folder) = {
            let screen = &terminal.state().screen;
            let whole = screen.whole_line(place.line)?;
            // The folder that the command above this line ran in.
            let folder = screen
                .commands()
                .rev()
                .find(|command| command.line().is_some_and(|line| line <= place.line))
                .and_then(|command| command.folder.clone());
            (screen.link_at(place), whole, folder)
        };
        let folders = || self.link_folders(id, terminal, folder.as_deref());
        if let Some(address) = given {
            // All cells next to this one with the same address.
            let same = |place: Place| terminal.state().screen.link_at(place).as_ref() == Some(&address);
            let (mut from, mut to) = (place, place);
            while from.column > 0 && same(Place { column: from.column - 1, ..from }) {
                from.column -= 1;
            }
            while same(Place { column: to.column + 1, ..to }) {
                to.column += 1;
            }
            return Some(LinkHere { from, to, goal: goal(address_target(&address)?, &folders())? });
        }
        let byte = whole.byte(place);
        // Behind the end of the text there is nothing.
        if whole.place(byte) != place && whole.place(byte).column + 1 != place.column {
            return None;
        }
        let link = at(&whole.text, byte)?;
        let (from, to) = (whole.place(link.range.start), whole.place(link.range.end - 1));
        Some(LinkHere { from, to, goal: goal(link.target, &folders())? })
    }

    fn link_folders(&self, id: TerminalId, terminal: &Terminal, of_command: Option<&str>) -> Vec<PathBuf> {
        let of_command = of_command.and_then(|folder| folder_on_this_computer(terminal.kind, folder));
        let started = match &terminal.shell {
            Shell::Own(_, start) => Some(start.folder.clone()),
            Shell::Model(..) => None,
        };
        let mut folders: Vec<PathBuf> = [of_command, self.folder(id), started].into_iter().flatten().collect();
        folders.retain(|folder| folder.is_absolute());
        folders.dedup();
        folders
    }

    /// Looks for text in the whole scrollback and shows the last hit, as a terminal is read from its end. Call it again
    /// with the same search when output has arrived. The error says what is wrong with the expression.
    pub fn find(&mut self, id: TerminalId, search: Search) -> Result<(), String> {
        let Some(terminal) = self.open.get_mut(&id) else {
            return Ok(());
        };
        let held = terminal.hit.and_then(|index| terminal.hits.get(index).copied());
        let same = terminal.search == search;
        let hits = terminal.state().screen.find(&search)?;
        terminal.search = search;
        terminal.hit = match held.filter(|_| same) {
            Some(held) => hits.iter().position(|hit| *hit == held),
            None => hits.len().checked_sub(1),
        };
        terminal.hits = hits;
        if !same {
            show_hit(terminal);
        }
        Ok(())
    }

    /// Goes to the next hit, or the one before.
    pub fn find_next(&mut self, id: TerminalId, back: bool) {
        if let Some(terminal) = self.open.get_mut(&id) {
            let from = terminal.hit.and_then(|index| terminal.hits.get(index)).map(|hit| hit.from);
            let from = from.unwrap_or(Place { line: u64::MAX, column: 0 });
            terminal.hit = step(&terminal.hits, from, back);
            show_hit(terminal);
        }
    }

    /// All hits, and which one is shown.
    pub fn hits(&self, id: TerminalId) -> (&[Hit], Option<usize>) {
        self.open.get(&id).map_or((&[], None), |terminal| (&terminal.hits, terminal.hit))
    }

    pub fn end_find(&mut self, id: TerminalId) {
        if let Some(terminal) = self.open.get_mut(&id) {
            (terminal.search, terminal.hits, terminal.hit) = (Search::default(), Vec::new(), None);
        }
    }

    /// Scrolls to the command above the first line shown, or to the next one below it.
    pub fn jump_to_command(&self, id: TerminalId, back: bool) {
        self.with_screen(id, |screen| match screen.command_line_from(screen.view_top(), back) {
            Some(line) => screen.show_from(line),
            None if !back => screen.show_end(),
            None => {}
        });
    }

    /// Commands of all the person's open terminals, without doubles; the last one of each terminal first.
    pub fn recent_commands(&self) -> Vec<String> {
        self.recent(|command| command.text.clone())
    }

    pub fn recent_folders(&self) -> Vec<String> {
        self.recent(|command| command.folder.clone())
    }

    fn recent(&self, of: impl Fn(&handshake_terminal_screen::Command) -> Option<String>) -> Vec<String> {
        let mut seen = HashSet::new();
        let own = self.open.values().rev().filter(|terminal| matches!(terminal.shell, Shell::Own(..)));
        own.flat_map(|terminal| terminal.state().screen.commands().rev().filter_map(&of).collect::<Vec<_>>())
            .filter(|text| seen.insert(text.clone()))
            .collect()
    }

    /// For suggestions at the prompt. `None` while a program runs, in the terminal of a model, or when the shell does
    /// not mark its prompt.
    pub fn suggestions(&self, id: TerminalId) -> Option<SuggestionJob> {
        let terminal = self.open.get(&id).filter(|terminal| matches!(terminal.shell, Shell::Own(..)))?;
        let typed = terminal.state().screen.typed()?;
        Some(SuggestionJob { typed, shell: terminal.kind, folder: self.folder(id), earlier: self.recent_commands() })
    }
}

fn show_hit(terminal: &Terminal) {
    if let Some(hit) = terminal.hit.and_then(|index| terminal.hits.get(index)) {
        let mut state = terminal.state();
        state.screen.reveal(hit.from.line);
        state.screen.select_between(hit.from, hit.to);
    }
}

fn goal(target: Target, folders: &[PathBuf]) -> Option<Goal> {
    match target {
        Target::Web(address) => Some(Goal::Web(address)),
        Target::File(file) => {
            let path = file.resolve(folders)?;
            let FileLink { line, column, .. } = file;
            Some(Goal::File { path, line, column })
        }
    }
}
