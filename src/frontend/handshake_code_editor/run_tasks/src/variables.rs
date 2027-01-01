use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::{Input, InputKind};

/// Where the person is in the editor. It fills variables such as `${file}`.
#[derive(Debug, Clone, Default)]
pub struct Place {
    pub folder: PathBuf,
    /// All project folders with their names, for `${workspaceFolder:name}`.
    pub folders: Vec<(String, PathBuf)>,
    pub file: Option<PathBuf>,
    /// The cursor, counted from 0.
    pub line: Option<usize>,
    pub column: Option<usize>,
    pub selected_text: Option<String>,
    /// For `${defaultBuildTask}`.
    pub default_build_task: Option<String>,
}

/// What only the person, a setting or a command of the editor can answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Question {
    Input(Input),
    /// Run this command of the editor, such as `pickProcess`. Its answer is a text.
    Command { name: String, args: Value },
    /// The value of a setting.
    Setting(String),
}

impl Question {
    /// Under this name the answer goes into [`Answers`].
    pub fn key(&self) -> String {
        match self {
            Self::Input(input) => format!("input:{}", input.id),
            Self::Command { name, .. } => format!("command:{name}"),
            Self::Setting(name) => format!("config:{name}"),
        }
    }
}

/// By [`Question::key`].
pub type Answers = HashMap<String, String>;

/// What must be asked before `value` can be filled in, each thing once.
pub fn questions(value: &Value, inputs: &[Input]) -> Result<Vec<Question>, String> {
    let mut found: Vec<Question> = Vec::new();
    let mut error = None;
    each_text(value, &mut |text| {
        for (_, name) in variables(text) {
            let question = match name.split_once(':') {
                Some(("command", name)) => Question::Command { name: name.to_owned(), args: Value::Null },
                Some(("config", name)) => Question::Setting(name.to_owned()),
                Some(("input", id)) => match inputs.iter().find(|input| input.id == id) {
                    Some(input) => Question::Input(input.clone()),
                    None => {
                        error = Some(format!("there is no input named {id}"));
                        continue;
                    }
                },
                _ => continue,
            };
            if !found.iter().any(|known| known.key() == question.key()) {
                found.push(question);
            }
        }
    });
    error.map_or(Ok(found), Err)
}

impl Input {
    /// The command of the editor that answers this, if it is not for the person.
    pub fn command(&self) -> Option<(&str, &Value)> {
        match &self.kind {
            InputKind::Command { command, args } => Some((command, args)),
            _ => None,
        }
    }
}

/// Fills in all variables of all texts. Fails when one has no value, and then says which.
pub fn fill(value: &Value, place: &Place, answers: &Answers) -> Result<Value, String> {
    Ok(match value {
        Value::String(text) => fill_text(text, place, answers)?.into(),
        Value::Array(list) => list.iter().map(|value| fill(value, place, answers)).collect::<Result<Vec<_>, _>>()?.into(),
        Value::Object(fields) => {
            let filled = fields.iter().map(|(name, value)| Ok((name.clone(), fill(value, place, answers)?)));
            Value::Object(filled.collect::<Result<_, String>>()?)
        }
        other => other.clone(),
    })
}

fn fill_text(text: &str, place: &Place, answers: &Answers) -> Result<String, String> {
    let mut filled = String::new();
    let mut rest = 0;
    for (range, name) in variables(text) {
        filled.push_str(&text[rest..range.start]);
        rest = range.end;
        match value_of(name, place, answers)? {
            Some(value) => filled.push_str(&value),
            // Not ours: a `${name}` of a shell.
            None => filled.push_str(&text[range]),
        }
    }
    filled.push_str(&text[rest..]);
    Ok(filled)
}

/// The places of `${..}` and what stands in them.
fn variables(text: &str) -> impl Iterator<Item = (std::ops::Range<usize>, &str)> {
    let mut from = 0;
    std::iter::from_fn(move || {
        let start = from + text[from..].find("${")?;
        let end = start + text[start..].find('}')?;
        from = end + 1;
        Some((start..end + 1, &text[start + 2..end]))
    })
}

fn each_text(value: &Value, visit: &mut impl FnMut(&str)) {
    match value {
        Value::String(text) => visit(text),
        Value::Array(list) => list.iter().for_each(|value| each_text(value, visit)),
        Value::Object(fields) => fields.values().for_each(|value| each_text(value, visit)),
        _ => {}
    }
}

/// `Ok(None)`: this is no variable of the editor.
fn value_of(name: &str, place: &Place, answers: &Answers) -> Result<Option<String>, String> {
    let (kind, argument) = name.split_once(':').map_or((name, None), |(kind, argument)| (kind, Some(argument)));
    let no = |what: &str| format!("${{{name}}} has no value: {what}");
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let file = || place.file.as_deref().ok_or_else(|| no("no file is open"));
    let folder = |argument: Option<&str>| match argument {
        None => Ok(place.folder.clone()),
        Some(wanted) => {
            let found = place.folders.iter().find(|(name, _)| name == wanted);
            found.map(|(_, folder)| folder.clone()).ok_or_else(|| no("there is no such folder"))
        }
    };
    let of_file = |part: fn(&Path) -> Option<&std::ffi::OsStr>| {
        file().map(|file| part(file).map(|part| part.to_string_lossy().into_owned()).unwrap_or_default())
    };
    let parent = |path: &Path| path.parent().map(Path::to_path_buf).unwrap_or_default();
    // Relative to the folder when the file is in it.
    let relative = |path: &Path, argument| {
        folder(argument).map(|folder| match path.strip_prefix(&folder) {
            Ok(inside) if inside.as_os_str().is_empty() => ".".to_owned(),
            Ok(inside) => text(inside),
            Err(_) => text(path),
        })
    };
    let name_of = |path: PathBuf| path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let value = match kind {
        "workspaceFolder" | "workspaceRoot" => text(&folder(argument)?),
        "workspaceFolderBasename" => name_of(folder(argument)?),
        "cwd" => text(&place.folder),
        "file" => text(file()?),
        "fileWorkspaceFolder" => {
            let inside = place.folders.iter().filter(|(_, folder)| file().is_ok_and(|file| file.starts_with(folder)));
            let deepest = inside.max_by_key(|(_, folder)| folder.components().count());
            text(deepest.map_or(&place.folder, |(_, folder)| folder))
        }
        "relativeFile" => relative(file()?, argument)?,
        "relativeFileDirname" => relative(&parent(file()?), argument)?,
        "fileBasename" => of_file(Path::file_name)?,
        "fileBasenameNoExtension" => of_file(Path::file_stem)?,
        "fileExtname" => {
            let extension = of_file(Path::extension)?;
            if extension.is_empty() { extension } else { format!(".{extension}") }
        }
        "fileDirname" => text(&parent(file()?)),
        "fileDirnameBasename" => name_of(parent(file()?)),
        "lineNumber" => (place.line.ok_or_else(|| no("no file is open"))? + 1).to_string(),
        "columnNumber" => (place.column.ok_or_else(|| no("no file is open"))? + 1).to_string(),
        "selectedText" => place.selected_text.clone().ok_or_else(|| no("no text is selected"))?,
        "defaultBuildTask" => place.default_build_task.clone().ok_or_else(|| no("there is no default build task"))?,
        "execPath" => text(&std::env::current_exe().map_err(|error| no(&error.to_string()))?),
        "pathSeparator" | "/" => std::path::MAIN_SEPARATOR.to_string(),
        "userHome" => {
            let home = std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
            home.map_err(|_| no("the home folder is not known"))?
        }
        // A missing variable is empty, as in a shell.
        "env" => std::env::var_os(argument.unwrap_or_default()).unwrap_or_default().to_string_lossy().into_owned(),
        "input" | "command" | "config" => answers.get(name).cloned().ok_or_else(|| no("it was not answered"))?,
        _ => return Ok(None),
    };
    Ok(Some(value))
}
