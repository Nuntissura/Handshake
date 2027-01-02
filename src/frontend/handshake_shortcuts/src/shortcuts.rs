use std::collections::HashSet;
use std::fmt;

use crate::file::{Entry, File};
use crate::{commands, rule::Rule, start_keys::start_keys, Chord, Command, Context, Keys, Problem, Row, Source, When, COMMANDS};

/// The shortcuts of the whole app. A change works at once; the host then stores [`Shortcuts::text`].
#[derive(Clone, Debug)]
pub struct Shortcuts {
    runs: HashSet<&'static str>,
    file: File,
    rules: Vec<Rule>,
    problems: Vec<Problem>,
    /// The person's text when it cannot be read. It is kept until the person repairs it.
    broken: Option<String>,
}

/// Why a change of a shortcut did not happen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// A model asked. A shortcut decides what a key of the person does, so only a person sets one.
    ByModel,
    /// The person's file cannot be read, and a change would lose it.
    FileBroken,
    UnknownCommand,
    /// The key writes a character, and the shortcut has no condition: it could not be typed any more.
    TakesTyping,
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ByModel => "Only a person can change shortcuts.",
            Self::FileBroken => "Your shortcuts file cannot be read. Repair it first.",
            Self::UnknownCommand => "There is no such command.",
            Self::TakesTyping => "This key writes a character. Add Ctrl or Alt, or a condition.",
        })
    }
}

/// The shortcuts a person chose before there was a file: of the app, of the code editor or of the notes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Old {
    App,
    Code,
    Notes,
}

impl Shortcuts {
    /// `runs` names the commands the host carries out. A key of any other command stays free, and no menu shows it.
    pub fn new<'a>(runs: impl IntoIterator<Item = &'a str>) -> Self {
        let (file, _) = File::read("").expect("the empty file is a list");
        let runs = runs.into_iter().filter_map(commands::find).map(|command| command.name).collect();
        let mut shortcuts = Self { runs, file, rules: Vec::new(), problems: Vec::new(), broken: None };
        shortcuts.apply();
        shortcuts
    }

    /// The host carries out these commands as well, as [`Shortcuts::new`] says.
    pub fn runs_also<'a>(&mut self, names: impl IntoIterator<Item = &'a str>) {
        self.runs.extend(names.into_iter().filter_map(commands::find).map(|command| command.name));
    }

    /// Takes over the person's `keybindings.json`. When it cannot be read, the start keys work and the text is kept.
    pub fn read(&mut self, text: &str) {
        match File::read(text) {
            Ok((file, problems)) => {
                (self.file, self.problems, self.broken) = (file, problems, None);
                self.apply();
            }
            Err(problem) => {
                let (file, _) = File::read("").expect("the empty file is a list");
                (self.file, self.broken) = (file, Some(text.to_owned()));
                self.apply();
                self.problems = vec![problem];
            }
        }
    }

    /// The text to store.
    pub fn text(&self) -> &str {
        self.broken.as_deref().unwrap_or(self.file.text())
    }

    /// What in the person's file has no effect.
    pub fn problems(&self) -> &[Problem] {
        &self.problems
    }

    pub(crate) fn rules(&self) -> impl Iterator<Item = &Rule> {
        self.rules.iter()
    }

    /// The shortcut that these keys belong to or begin.
    pub(crate) fn first(&self, pressed: &[Chord], context: &Context) -> Option<&Rule> {
        self.rules.iter().rev().find(|rule| {
            rule.keys.starts_with(pressed)
                && rule.command.is_none_or(|command| self.runs.contains(command.name))
                && rule.when.holds(context)
        })
    }

    /// The keys that run this command where the person works, as a menu shows them. Keys that do not work there are
    /// not given.
    pub fn label(&self, command: &str, context: &Context) -> Option<String> {
        let command = commands::find(command)?;
        self.rules
            .iter()
            .rev()
            .filter(|rule| rule.command == Some(command) && rule.args.is_none())
            .find(|rule| {
                let chords = rule.keys.chords();
                // Every key on the way must lead here: a shorter shortcut would take the first one.
                (1..chords.len()).all(|count| {
                    self.first(&chords[..count], context).is_some_and(|first| first.keys.chords().len() > count)
                }) && self.first(chords, context).is_some_and(|first| std::ptr::eq(first, *rule))
            })
            .map(|rule| rule.keys.to_string())
    }

    /// Every command the host carries out, one line for each of its shortcuts.
    pub fn rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        for command in COMMANDS.iter().filter(|command| self.runs.contains(command.name)) {
            let before = rows.len();
            rows.extend(self.rules.iter().filter(|rule| rule.command == Some(command)).filter_map(Row::of));
            if rows.len() == before {
                rows.push(Row { command, keys: None, when: When::default(), args: None, source: Source::Start });
            }
        }
        rows
    }

    /// The lines with all these words in the name, the keys or the condition. Keys between quotes must be exactly those.
    pub fn search(&self, text: &str) -> Vec<Row> {
        let text = text.trim();
        let exact = text.strip_prefix('"').map(|rest| Keys::parse(rest.trim_end_matches('"')));
        let words: Vec<String> = text.split_whitespace().map(str::to_lowercase).collect();
        let mut rows = self.rows();
        rows.retain(|row| match &exact {
            Some(keys) => keys.is_some() && row.keys == *keys,
            None => {
                let keys = row.keys.as_ref().map(|keys| keys.to_string()).unwrap_or_default();
                let line =
                    format!("{} {} {} {keys} {}", row.command.title, row.command.name, row.command.vscode, row.when);
                let line = line.to_lowercase();
                words.iter().all(|word| line.contains(word))
            }
        });
        rows
    }

    /// Gives a command these keys, in place of `instead` when that is given.
    pub fn set(
        &mut self,
        command: &str,
        instead: Option<&Row>,
        keys: &Keys,
        when: &When,
        by_model: bool,
    ) -> Result<(), Refused> {
        let command = self.may_change(command, by_model)?;
        if takes_typing(keys, when) {
            return Err(Refused::TakesTyping);
        }
        if let Some(Row { keys: Some(old), when: old_when, .. }) = instead {
            self.take_keys(command, old, old_when);
        }
        // A start key that was taken away before comes back by itself.
        self.drop_entries(|entry| {
            let named = entry.command.strip_prefix('-').unwrap_or(&entry.command);
            commands::find(named) == Some(command) && same(entry, keys, when)
        });
        // When another command got these keys later, only an entry after it puts them back.
        let wins = self.rules.iter().rev().find(|rule| rule.keys == *keys && rule.when == *when);
        if wins.is_none_or(|rule| rule.command != Some(command)) {
            self.add(command.name, keys, when, instead.and_then(|row| row.args.clone()));
        }
        Ok(())
    }

    /// Takes one shortcut away from its command.
    pub fn remove(&mut self, row: &Row, by_model: bool) -> Result<(), Refused> {
        let command = self.may_change(row.command.name, by_model)?;
        if let Some(keys) = &row.keys {
            self.take_keys(command, keys, &row.when);
        }
        Ok(())
    }

    /// Back to the start keys of this command.
    pub fn reset(&mut self, command: &str, by_model: bool) -> Result<(), Refused> {
        let command = self.may_change(command, by_model)?;
        self.drop_entries(|entry| {
            commands::find(entry.command.strip_prefix('-').unwrap_or(&entry.command)) == Some(command)
        });
        Ok(())
    }

    /// Takes over choices from before the file, as (place, command, keys). Each replaces all keys its command had there.
    pub fn take_over(&mut self, choices: &[(Old, &str, &str)]) {
        let chosen: Vec<_> = choices
            .iter()
            .filter_map(|(place, name, keys)| {
                let command = commands::find(name)?;
                let when = match place {
                    Old::App => When::default(),
                    Old::Code => When::parse("editorTextFocus").ok()?,
                    Old::Notes => When::parse("noteFocus").ok()?,
                };
                let keys = Keys::parse(keys).filter(|keys| !takes_typing(keys, &When::default()))?;
                Some((command, keys, when))
            })
            .collect();
        for (command, keys, when) in &chosen {
            let elsewhere = When::parse(&if when.always() { "false".to_owned() } else { format!("!({when})") });
            let old: Vec<(Keys, When)> = self
                .rules
                .iter()
                .filter(|rule| rule.command == Some(command) && rule.keys != *keys && rule.when.can_meet(when))
                .map(|rule| (rule.keys.clone(), rule.when.clone()))
                .collect();
            for (keys, old_when) in old {
                // A key that also works elsewhere stays there, and does nothing here.
                if elsewhere.as_ref().is_ok_and(|elsewhere| old_when.can_meet(elsewhere)) {
                    self.add("", &keys, when, None);
                } else {
                    self.add(&format!("-{}", command.name), &keys, &old_when, None);
                }
            }
        }
        for (command, keys, when) in &chosen {
            self.add(command.name, keys, when, None);
        }
    }

    fn may_change(&self, command: &str, by_model: bool) -> Result<&'static Command, Refused> {
        if by_model {
            return Err(Refused::ByModel);
        }
        if self.broken.is_some() {
            return Err(Refused::FileBroken);
        }
        commands::find(command).ok_or(Refused::UnknownCommand)
    }

    fn take_keys(&mut self, command: &'static Command, keys: &Keys, when: &When) {
        self.drop_entries(|entry| commands::find(&entry.command) == Some(command) && same(entry, keys, when));
        if self.rules.iter().any(|rule| rule.command == Some(command) && rule.keys == *keys && rule.when == *when) {
            self.add(&format!("-{}", command.name), keys, when, None);
        }
    }

    fn add(&mut self, command: &str, keys: &Keys, when: &When, args: Option<serde_json::Value>) {
        let entry = Entry { key: keys.written(), command: command.to_owned(), when: when.to_string(), args };
        self.read(&self.file.with(&entry));
    }

    fn drop_entries(&mut self, gone: impl Fn(&Entry) -> bool) {
        while let Some(text) = self.file.without(&gone) {
            self.read(&text);
        }
    }

    fn apply(&mut self) {
        self.rules = start_keys();
        for placed in self.file.entries() {
            if let Err(text) = add_entry(&mut self.rules, &placed.entry) {
                self.problems.push(Problem { line: placed.line, text });
            }
        }
        self.problems.sort_by_key(|problem| problem.line);
    }
}

fn same(entry: &Entry, keys: &Keys, when: &When) -> bool {
    Keys::parse(&entry.key).as_ref() == Some(keys) && When::parse(&entry.when).as_ref() == Ok(when)
}

fn takes_typing(keys: &Keys, when: &When) -> bool {
    when.always() && keys.chords()[0].writes()
}

fn add_entry(rules: &mut Vec<Rule>, entry: &Entry) -> Result<(), String> {
    let when = When::parse(&entry.when)?;
    let keys = Keys::parse(&entry.key).ok_or_else(|| format!("the keys \"{}\" are not known", entry.key));
    let named = |name: &str| commands::find(name).ok_or_else(|| format!("there is no command \"{name}\""));
    if let Some(name) = entry.command.strip_prefix('-') {
        let command = named(name)?;
        // Without keys or without a condition it means all of them.
        let keys = if entry.key.is_empty() { None } else { Some(keys?) };
        rules.retain(|rule| {
            rule.command != Some(command)
                || keys.as_ref().is_some_and(|keys| rule.keys != *keys)
                || !when.always() && rule.when != when
        });
        return Ok(());
    }
    let keys = keys?;
    let command = if entry.command.is_empty() { None } else { Some(named(&entry.command)?) };
    if takes_typing(&keys, &when) {
        return Err(Refused::TakesTyping.to_string());
    }
    rules.push(Rule { keys, command, when, args: entry.args.clone(), source: Source::Person });
    Ok(())
}
