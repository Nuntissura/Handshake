use std::path::{Path, PathBuf};

use handshake_terminal_input::{asks_first, key, paste, Key, Mods};
use handshake_terminal_profiles::{change_folder, quote_path, run_file};
use handshake_terminal_screen::Modes;

use crate::{Shell, TerminalId, Terminals};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pasted {
    Done,
    /// Several lines, which the shell runs as they arrive. Ask the person, then paste with `sure`.
    AskFirst {
        lines: usize,
    },
    /// The terminal is a model's, and this person does not hold it.
    NotYours,
}

impl Terminals {
    /// Types text as it came from the keyboard. False when this person may not type there.
    pub fn text(&self, id: TerminalId, text: &str) -> bool {
        self.type_with(id, |_| Some(text.to_owned()))
    }

    /// A key that is not text. False when the terminal has no use for it, and the host may.
    pub fn key(&self, id: TerminalId, pressed: Key, mods: Mods) -> bool {
        self.type_with(id, |modes| key(pressed, mods, modes))
    }

    /// Typing goes back to the end of the output and drops the selection.
    fn type_with(&self, id: TerminalId, text: impl FnOnce(Modes) -> Option<String>) -> bool {
        let Some(terminal) = self.open.get(&id).filter(|terminal| terminal.may_type()) else {
            return false;
        };
        let text = {
            let mut state = terminal.state();
            let Some(text) = text(state.screen.modes()) else {
                return false;
            };
            state.screen.show_end();
            state.screen.clear_selection();
            text
        };
        terminal.send(text)
    }

    pub fn paste(&self, id: TerminalId, text: &str, sure: bool) -> Pasted {
        let warning = self.settings.paste_warning;
        let Some(terminal) = self.open.get(&id).filter(|terminal| terminal.may_type()) else {
            return Pasted::NotYours;
        };
        let modes = terminal.state().screen.modes();
        if !sure && asks_first(text, warning, modes) {
            return Pasted::AskFirst { lines: text.trim_end().lines().count() };
        }
        if self.type_with(id, |modes| Some(paste(text, modes))) {
            Pasted::Done
        } else {
            Pasted::NotYours
        }
    }

    /// Types the names of dropped files, quoted for the shell. Does not press Enter. The error names a file that the
    /// shell has no safe way to write.
    pub fn drop_files(&self, id: TerminalId, files: &[PathBuf]) -> Result<bool, PathBuf> {
        let Some(terminal) = self.open.get(&id) else {
            return Ok(false);
        };
        let mut names = Vec::new();
        for file in files {
            names.push(quote_path(terminal.kind, file).ok_or_else(|| file.clone())?);
        }
        Ok(self.type_with(id, |modes| Some(paste(&names.join(" "), modes))))
    }

    /// Runs text in a terminal, such as the selection of the code editor: pastes it and presses Enter. Only in the
    /// person's own terminals.
    pub fn run(&self, id: TerminalId, text: &str) -> bool {
        let own = self.open.get(&id).is_some_and(|terminal| matches!(terminal.shell, Shell::Own(..)));
        own && self.type_with(id, |modes| Some(paste(text.trim_end_matches(['\r', '\n']), modes) + "\r"))
    }

    /// Runs a file, such as the active one of the code editor.
    pub fn run_file(&self, id: TerminalId, file: &Path) -> bool {
        self.open.get(&id).and_then(|terminal| run_file(terminal.kind, file)).is_some_and(|line| self.run(id, &line))
    }

    pub fn go_to_folder(&self, id: TerminalId, folder: &Path) -> bool {
        self.open
            .get(&id)
            .and_then(|terminal| change_folder(terminal.kind, folder))
            .is_some_and(|line| self.run(id, &line))
    }

    /// Runs an earlier command again.
    pub fn run_again(&self, id: TerminalId, command: u64) -> bool {
        let text = self.with_screen(id, |screen| {
            screen.commands().find(|held| held.id == command).and_then(|held| held.text.clone())
        });
        text.flatten().is_some_and(|text| self.run(id, &text))
    }

    /// Tells the program that the terminal got or lost the focus, if it asked for that.
    pub fn focus_changed(&self, id: TerminalId, focused: bool) {
        if let Some(terminal) = self.open.get(&id) {
            let wants = terminal.state().screen.modes().focus_reports;
            if wants {
                terminal.send(if focused { "\x1b[I" } else { "\x1b[O" }.to_owned());
            }
        }
    }

    /// The room a terminal has now. The terminal of a model keeps its own size.
    pub fn resize(&self, id: TerminalId, rows: u16, columns: u16, cell_pixels: (u16, u16)) {
        if let Some(Shell::Own(own, _)) = self.open.get(&id).map(|terminal| &terminal.shell) {
            own.state().screen.set_cell_pixels(cell_pixels.0, cell_pixels.1);
            own.resize(rows, columns);
        }
    }
}
