//! Carries out what the person chose, and the lists and questions to choose from.

use std::path::Path;

use handshake_shell_part::{OpenTarget, PartContext};
use handshake_terminal_panel::profiles::{Places, Profile, open_outside};
use handshake_terminal_panel::{Close, Goal, Label, Pasted, TerminalId};
use kumihimo_ui::icons;

use crate::deed::{Asks, Deed};
use crate::sheet::{Item, Sheet};
use crate::suggest::Suggestions;
use crate::terminal::TerminalPart;

const COLORS: [&str; 7] = ["red", "green", "yellow", "blue", "magenta", "cyan", "white"];
/// Icons of Kumihimo that say something about a terminal.
const ICONS: [&str; 16] = [
    "play", "gear", "folder", "graph", "jobs", "project", "star", "cpu", "user", "lock", "link", "library", "timeline",
    "warning", "pin", "text",
];

impl TerminalPart {
    pub(crate) fn copy(&mut self, text: Option<String>, context: &PartContext<'_>) {
        if let Some(text) = text.filter(|text| !text.is_empty()) {
            if let Err(code) = context.copy(&text) {
                self.said = Some(format!("The text was not copied ({code})."));
            }
        }
    }

    fn paste(&mut self, terminal: TerminalId, text: &str, sure: bool) {
        match self.terminals.paste(terminal, text, sure) {
            Pasted::Done => {}
            Pasted::AskFirst { lines } => {
                let question = format!("Paste {lines} lines? The shell can run each of them as it arrives.");
                let deed = Deed::PasteText { terminal, text: text.to_owned() };
                self.open_sheet(Sheet::question(question, vec![("Paste", deed), ("Cancel", Deed::Nothing)]));
            }
            Pasted::NotYours => {
                self.said = Some("A model types in this terminal. Take it over to paste here.".to_owned());
            }
        }
    }

    fn places(&self) -> Places {
        Places::of_this_computer(self.project.iter().map(|project| project.folder.clone()).collect())
    }

    fn shells(&self) -> Vec<Profile> {
        self.terminals.settings().profiles.all(&self.places())
    }

    pub(crate) fn done(&mut self, deed: Deed, context: &mut PartContext<'_>) {
        let front = self.terminals.tabs().active();
        match deed {
            Deed::Nothing => {}
            Deed::New(profile) => self.open(profile, None),
            Deed::Split => {
                if let Some(Err(problem)) = front.map(|front| self.terminals.split(front)) {
                    self.said = Some(format!("The terminal was not split: {problem}"));
                }
            }
            Deed::Close { terminal, sure } => {
                if self.terminals.close(terminal, sure) == Close::AskFirst {
                    let close = Deed::Close { terminal, sure: true };
                    let question = "A command still runs in this terminal. Closing stops it.".to_owned();
                    self.open_sheet(Sheet::question(question, vec![("Keep it", Deed::Nothing), ("Close", close)]));
                } else {
                    self.bells.remove(&terminal);
                }
            }
            Deed::Restart(terminal) => {
                if let Err(problem) = self.terminals.restart(terminal) {
                    self.said = Some(format!("The shell was not started again: {problem}"));
                }
            }
            Deed::Show(terminal) => self.terminals.arrange(|tabs| {
                tabs.activate(terminal);
            }),
            Deed::NextTab { back } => self.terminals.arrange(|tabs| tabs.next_tab(back)),
            Deed::NextPane { back } => self.terminals.arrange(|tabs| tabs.next_pane(back)),
            Deed::MoveTab { back } => self.terminals.arrange(|tabs| {
                let at = tabs.active_index();
                if let Some(to) = if back { at.checked_sub(1) } else { Some(at + 1) } {
                    tabs.move_tab(at, to);
                }
            }),
            Deed::Unsplit => self.terminals.arrange(|tabs| {
                if let Some(front) = front {
                    tabs.unsplit(front);
                }
            }),
            Deed::Join => self.terminals.arrange(|tabs| {
                let before = tabs.active_index().checked_sub(1).and_then(|at| tabs.all().get(at));
                let beside = before.and_then(|tab| tab.panes.last()).map(|pane| pane.terminal);
                if let (Some(front), Some(beside)) = (front, beside) {
                    tabs.join(front, beside);
                }
            }),
            Deed::Copy => {
                let text = front.and_then(|front| self.terminals.selected_text(front));
                self.copy(text, context);
            }
            Deed::CopyText(text) => self.copy(Some(text), context),
            Deed::CopyOutput(terminal, command) => {
                let text = self.terminals.with_screen(terminal, |screen| screen.command_output(command)).flatten();
                self.copy(text, context);
            }
            Deed::Paste => match (front, context.paste()) {
                (Some(front), Ok(Some(text))) => self.paste(front, &text, false),
                (_, Err(code)) => self.said = Some(format!("The clipboard could not be read ({code}).")),
                _ => {}
            },
            Deed::PasteText { terminal, text } => self.paste(terminal, &text, true),
            Deed::SelectAll => {
                front.and_then(|front| self.terminals.with_screen(front, |screen| screen.select_all()));
            }
            Deed::Run(text) => self.run_here(|terminals, terminal| terminals.run(terminal, &text)),
            Deed::RunAgain(terminal, command) => {
                if !self.terminals.run_again(terminal, command) {
                    self.said = Some("The command cannot be run again here.".to_owned());
                }
            }
            Deed::GoTo(folder) => {
                self.run_here(|terminals, terminal| terminals.go_to_folder(terminal, Path::new(&folder)));
            }
            Deed::JumpToCommand { back } => {
                if let Some(front) = front {
                    self.terminals.jump_to_command(front, back);
                }
            }
            Deed::ScrollPage { back } => {
                front.and_then(|front| {
                    self.terminals.with_screen(front, |screen| {
                        let page = screen.rows().saturating_sub(1).max(1) as i64;
                        screen.scroll(if back { -page } else { page });
                    })
                });
            }
            Deed::Suggest => self.suggestions = front.map(Suggestions::new),
            Deed::Name(name) => self.label(|label| label.name = Some(name).filter(|name| !name.is_empty())),
            Deed::Icon(icon) => self.label(|label| label.icon = icon),
            Deed::Color(color) => self.label(|label| label.color = color),
            Deed::Follow(Goal::File { path, line, column }) => context.open(OpenTarget::File { path, line, column }),
            Deed::Follow(Goal::Web(address)) => {
                let question = format!("Open this address in the browser?\n{address}");
                let answers = vec![("Open", Deed::OpenWeb(address)), ("Cancel", Deed::Nothing)];
                self.open_sheet(Sheet::question(question, answers).private());
            }
            Deed::OpenWeb(address) => {
                // The browser that the person chose in Windows. Not through a shell, so nothing in the address is run.
                let mut browser = std::process::Command::new("rundll32.exe");
                if let Err(problem) = browser.args(["url.dll,FileProtocolHandler", &address]).spawn() {
                    self.said = Some(format!("The browser did not open: {problem}"));
                }
            }
            Deed::OpenOutside(name) => {
                let folder = front.and_then(|front| self.terminals.folder(front));
                let folder = folder.or_else(|| self.project.as_ref().map(|project| project.folder.clone()));
                let profile = self.shells().into_iter().find(|profile| profile.name == name);
                if let (Some(folder), Some(profile)) = (folder, profile) {
                    if let Err(problem) = open_outside(&profile, &folder, &self.places()) {
                        self.said = Some(format!("The terminal of Windows did not open: {problem}"));
                    }
                }
            }
            Deed::TakeOver(terminal) => {
                if let Err(problem) = self.terminals.take_over(terminal) {
                    self.said = Some(problem);
                }
            }
            Deed::GiveBack(terminal) => self.terminals.give_back(terminal),
            Deed::Find(search) => {
                let problem = front.and_then(|front| self.terminals.find(front, search).err());
                self.say_hits(front, problem);
            }
            Deed::FindNext { back } => {
                if let Some(front) = front {
                    self.terminals.find_next(front, back);
                }
                self.say_hits(front, None);
            }
            Deed::CloseWindow => {
                self.may_close = true;
                context.close_window();
            }
            Deed::Ask(asks) => {
                if let Some(sheet) = self.ask(asks, front) {
                    self.open_sheet(sheet);
                }
            }
        }
    }

    fn label(&mut self, change: impl FnOnce(&mut Label)) {
        self.terminals.arrange(|tabs| {
            if let Some(label) = tabs.active().and_then(|front| tabs.label_mut(front)) {
                change(label);
            }
        });
    }

    fn say_hits(&self, front: Option<TerminalId>, problem: Option<String>) {
        let Some(sheet) = &self.sheet else {
            return;
        };
        match (problem, front.map(|front| self.terminals.hits(front))) {
            (Some(problem), _) => sheet.say(problem, true),
            (None, Some((hits, Some(at)))) => sheet.say(format!("{} of {}", at + 1, hits.len()), false),
            _ => sheet.say("No hits".to_owned(), false),
        }
    }

    /// None when it is open already.
    fn ask(&mut self, asks: Asks, front: Option<TerminalId>) -> Option<Sheet> {
        Some(match asks {
            Asks::Menu => self.menu(front),
            Asks::Shells => {
                let usual = self.terminals.settings().profiles.default_profile(&self.places());
                let usual = usual.map(|profile| profile.name);
                let item = |profile: Profile| {
                    let note = if Some(&profile.name) == usual.as_ref() { "usual" } else { "" };
                    Item::new(profile.name.clone(), note, Deed::New(Some(profile.name)))
                };
                Sheet::choose("New terminal with", self.shells().into_iter().map(item).collect())
            }
            Asks::OutsideShells => {
                let item = |profile: Profile| Item::new(profile.name.clone(), "", Deed::OpenOutside(profile.name));
                Sheet::choose("Open outside Handshake", self.shells().into_iter().map(item).collect())
            }
            Asks::Terminals => {
                let item = |terminal: TerminalId| {
                    let status = self.terminals.status(terminal)?;
                    let state = match (status.exit_code, status.busy) {
                        (Some(_), _) => "ended",
                        (None, true) => "a command runs",
                        (None, false) => "",
                    };
                    Some(Item::new(status.name, state, Deed::Show(terminal)))
                };
                Sheet::choose("Open terminals", self.terminals.tabs().terminals().filter_map(item).collect())
            }
            Asks::RecentCommands => {
                let commands = self.terminals.recent_commands().into_iter();
                let items = commands.map(|command| Item::new(command.clone(), "", Deed::Run(command))).collect();
                Sheet::choose("Run a command again", items).private()
            }
            Asks::RecentFolders => {
                let folders = self.terminals.recent_folders().into_iter();
                let items = folders.map(|folder| Item::new(folder.clone(), "", Deed::GoTo(folder))).collect();
                Sheet::choose("Go to a folder", items).private()
            }
            Asks::Find => {
                if self.sheet.as_ref().is_some_and(Sheet::is_find) {
                    self.sheet_has_keys = true;
                    return None;
                }
                let selected = front.and_then(|front| self.terminals.selected_text(front));
                Sheet::find(selected.filter(|text| !text.contains('\n')).unwrap_or_default())
            }
            Asks::Name => {
                let name = front.and_then(|front| self.terminals.tabs().label(front)?.name.clone());
                Sheet::name(name.unwrap_or_default())
            }
            Asks::Icon => {
                let known = ICONS.into_iter().filter(|name| icons::ui(name).is_some());
                let own = known.map(|name| Item::new(name, "", Deed::Icon(Some(name.to_owned()))));
                let items = std::iter::once(Item::new("As its shell", "", Deed::Icon(None))).chain(own);
                Sheet::choose("Icon of the terminal", items.collect())
            }
            Asks::Color => {
                let own = COLORS.into_iter().map(|name| Item::new(name, "", Deed::Color(Some(name.to_owned()))));
                let items = std::iter::once(Item::new("As its shell", "", Deed::Color(None))).chain(own);
                Sheet::choose("Colour of the terminal", items.collect())
            }
        })
    }

    fn menu(&self, front: Option<TerminalId>) -> Sheet {
        let mut items = Vec::new();
        let mut add = |text: &str, deed: Deed| items.push(Item::new(text, "", deed));
        if let Some(front) = front {
            if let Some((_, link)) = self.link.as_ref().filter(|link| link.0 == front) {
                let web = matches!(link.goal, Goal::Web(_));
                let name = if web { "Open the address here" } else { "Open the file here" };
                add(name, Deed::Follow(link.goal.clone()));
            }
            if self.terminals.with_screen(front, |screen| screen.selected().is_some()) == Some(true) {
                add("Copy", Deed::Copy);
            }
            add("Paste", Deed::Paste);
            add("Select all", Deed::SelectAll);
            add("Find", Deed::Ask(Asks::Find));
            add("Run a command again", Deed::Ask(Asks::RecentCommands));
            add("Go to a folder", Deed::Ask(Asks::RecentFolders));
            add("Suggestions", Deed::Suggest);
            add("Command before", Deed::JumpToCommand { back: true });
            add("Next command", Deed::JumpToCommand { back: false });
        }
        add("New terminal", Deed::New(None));
        add("New terminal with another shell", Deed::Ask(Asks::Shells));
        if let Some(front) = front {
            let tabs = self.terminals.tabs();
            add("Split", Deed::Split);
            if tabs.find(front).is_some_and(|(tab, _)| tabs.all()[tab].panes.len() > 1) {
                add("Give it a tab of its own", Deed::Unsplit);
            }
            if tabs.active_index() > 0 {
                add("Put it beside the tab before it", Deed::Join);
                add("Move the tab to the left", Deed::MoveTab { back: true });
            }
            if tabs.active_index() + 1 < tabs.all().len() {
                add("Move the tab to the right", Deed::MoveTab { back: false });
            }
            add("Name", Deed::Ask(Asks::Name));
            add("Icon", Deed::Ask(Asks::Icon));
            add("Colour", Deed::Ask(Asks::Color));
            add("Start the shell again", Deed::Restart(front));
        }
        add("Open a terminal outside Handshake", Deed::Ask(Asks::OutsideShells));
        if let Some(front) = front {
            add("Close", Deed::Close { terminal: front, sure: false });
        }
        Sheet::choose("Terminal", items)
    }
}
