use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use handshake_code_editor_helper_process::Program;
use handshake_dependencies::{shell_path, Places};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::settings_file::{entries, for_this_system, inputs, merge, read};
use crate::shell::{find_program, places, Quoting, Shell, Word};
use crate::{fill, questions, Answers, Input, Matcher, Place, Question};

/// The content of `.vscode/tasks.json`.
#[derive(Debug, Clone, Default)]
pub struct TasksFile {
    pub tasks: Vec<Task>,
    pub inputs: Vec<Input>,
    /// What is wrong in the file. The rest of it still works.
    pub problems: Vec<String>,
}

/// Something to run, as the person wrote it or as it was found in the project.
#[derive(Debug, Clone)]
pub struct Task {
    /// Also its id: no two tasks of a project have the same.
    pub label: String,
    pub detail: Option<String>,
    /// Who made it: `Workspace` for tasks.json, or the tool it was found for.
    pub source: String,
    pub group: Option<Group>,
    /// Not for the list, only for other tasks.
    pub hidden: bool,
    /// Runs on until it is stopped, such as a watcher.
    pub background: bool,
    /// Starts by itself when the folder is opened.
    pub on_folder_open: bool,
    pub show: Show,
    pub(crate) depends_on: Vec<String>,
    pub(crate) in_sequence: bool,
    pub(crate) command: Option<Command>,
    pub(crate) matchers: Vec<Matcher>,
    /// Its output is the JSON of Cargo.
    pub(crate) reports_json: bool,
    /// Everything as it stands in the file, with unfilled variables.
    fields: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    /// `build`, `test`, `clean`, `rebuild` or `none`.
    pub kind: String,
    /// The one that the key for building or testing runs.
    pub default: bool,
}

/// `presentation`: what the screen does with the output.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Show {
    /// `always`, `silent` (only when something goes wrong) or `never`.
    pub reveal: String,
    /// `never`, `onProblem` or `always`.
    pub reveal_problems: String,
    pub focus: bool,
    pub clear: bool,
    pub close: bool,
    /// Write the command above the output.
    pub echo: bool,
}

impl Default for Show {
    fn default() -> Self {
        Self {
            reveal: "always".to_owned(),
            reveal_problems: "never".to_owned(),
            focus: false,
            clear: false,
            close: false,
            echo: true,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Command {
    in_shell: bool,
    program: Word,
    args: Vec<Word>,
    folder: Option<PathBuf>,
    env: BTreeMap<String, Option<String>>,
    shell: Option<Shell>,
    /// A tool that a project usually has in `node_modules` itself; that one comes first.
    from_project: bool,
}

impl TasksFile {
    /// Reads it from a project folder. Without the file it is empty.
    pub fn read(folder: &Path) -> Result<Self, String> {
        let Some(mut file) = read(&folder.join(".vscode").join("tasks.json"))? else { return Ok(Self::default()) };
        if !matches!(file.get("version").and_then(Value::as_str), None | Some("2.0.0")) {
            return Err("only version 2.0.0 of tasks.json is supported".to_owned());
        }
        let mut problems = Vec::new();
        let inputs = inputs(&file, &mut problems);
        let list = file.remove("tasks");
        file.retain(|name, _| name != "version" && name != "inputs");
        // What stands beside the list holds for every task in it.
        let common = for_this_system(file);
        let tasks = entries(list.as_ref(), &mut problems, |task| {
            let own = task.as_object().cloned().ok_or("a task must be an object")?;
            let mut fields = common.clone();
            merge(&mut fields, for_this_system(own));
            Task::from_fields(fields, "Workspace")
        });
        Ok(Self { tasks, inputs, problems })
    }

    /// Adds the tasks of [`detect_tasks`](crate::detect_tasks). Where the file describes one of them itself, that wins.
    pub fn add_found(&mut self, found: Vec<Task>) {
        for task in found {
            if !self.tasks.iter().any(|known| known.label == task.label) {
                self.tasks.push(task);
            }
        }
    }
}

impl Task {
    pub(crate) fn from_fields(fields: Map<String, Value>, source: &str) -> Result<Self, String> {
        let label = label_of(&fields).ok_or("a task has no label")?;
        Self::read_fields(&label, &fields, source).map_err(|error| format!("{label}: {error}"))
    }

    fn read_fields(label: &str, fields: &Map<String, Value>, source: &str) -> Result<Self, String> {
        let field = |name: &str| fields.get(name).unwrap_or(&Value::Null);
        let on = |name: &str| *field(name) == true;
        let group = match field("group") {
            Value::String(kind) => Some(Group { kind: kind.clone(), default: false }),
            Value::Object(group) => group.get("kind").and_then(Value::as_str).map(|kind| Group {
                kind: kind.to_owned(),
                default: group.get("isDefault") == Some(&Value::Bool(true)),
            }),
            _ => None,
        };
        let depends_on = match field("dependsOn") {
            Value::Array(list) => list.iter().filter_map(task_name).collect(),
            other => task_name(other).into_iter().collect(),
        };
        let tool = tool_command(fields);
        let mut command = Command::read(tool.as_ref().map_or(fields, |tool| &tool.command))?;
        if let (Some(command), Some(tool)) = (&mut command, &tool) {
            command.from_project = tool.from_project;
        }
        if command.is_none() && Vec::is_empty(&depends_on) {
            return Err("there is no command".to_owned());
        }
        let usual_matcher = tool.map_or(Value::Null, |tool| tool.matcher.into());
        let matchers = Matcher::read(fields.get("problemMatcher").unwrap_or(&usual_matcher))?;
        let show = match field("presentation") {
            Value::Null => Show::default(),
            show => Show::deserialize(show).map_err(|error| format!("presentation: {error}"))?,
        };
        Ok(Self {
            label: label.to_owned(),
            detail: field("detail").as_str().map(str::to_owned),
            source: source.to_owned(),
            group,
            hidden: on("hide"),
            background: on("isBackground"),
            on_folder_open: field("runOptions")["runOn"] == "folderOpen",
            show,
            depends_on,
            in_sequence: *field("dependsOrder") == "sequence",
            command,
            matchers,
            reports_json: false,
            fields: fields.clone(),
        })
    }

    /// For a [`ProblemReader`](crate::ProblemReader), when the task runs somewhere else, such as in a terminal.
    pub fn matchers(&self) -> &[Matcher] {
        &self.matchers
    }

    /// The command line, for a person who wants to run it in a terminal with this shell. Its variables must be filled in.
    pub fn command_line(&self, shell: &Shell) -> Option<String> {
        self.command.as_ref().map(|command| command.line(shell))
    }

    pub(crate) fn questions(&self, inputs: &[Input]) -> Result<Vec<Question>, String> {
        questions(&Value::Object(self.fields.clone()), inputs).map_err(|error| format!("{}: {error}", self.label))
    }

    /// The same task with all variables filled in.
    pub(crate) fn filled(&self, place: &Place, answers: &Answers) -> Result<Self, String> {
        let filled = fill(&Value::Object(self.fields.clone()), place, answers).map_err(|error| format!("{}: {error}", self.label))?;
        let Value::Object(fields) = filled else { return Err(format!("{}: it cannot be read", self.label)) };
        Self::read_fields(&self.label, &fields, &self.source).map_err(|error| format!("{}: {error}", self.label))
    }
}

impl Command {
    fn read(fields: &Map<String, Value>) -> Result<Option<Self>, String> {
        let Some(program) = fields.get("command").filter(|command| !command.is_null()) else { return Ok(None) };
        let options = fields.get("options").unwrap_or(&Value::Null);
        let in_shell = match fields.get("type").and_then(Value::as_str) {
            None | Some("shell") => true,
            Some("process") => false,
            Some(other) => return Err(format!("tasks of type {other} are not known")),
        };
        let shell = match &options["shell"] {
            Value::Null => None,
            shell => {
                let program = shell["executable"].as_str().ok_or("the shell has no executable")?;
                let args = shell["args"].as_array();
                let args = args.map(|args| args.iter().filter_map(Value::as_str).map(str::to_owned).collect());
                Some(Shell { path: program.into(), args })
            }
        };
        let env = options["env"].as_object().into_iter().flatten();
        Ok(Some(Self {
            in_shell,
            program: word(program)?,
            args: fields.get("args").and_then(Value::as_array).into_iter().flatten().map(word).collect::<Result<_, _>>()?,
            folder: options["cwd"].as_str().map(PathBuf::from),
            env: env.map(|(name, value)| (name.clone(), plain(value))).collect(),
            shell,
            from_project: false,
        }))
    }

    pub(crate) fn folder(&self, project: &Path) -> PathBuf {
        self.folder.as_ref().map_or_else(|| project.to_path_buf(), |folder| project.join(folder))
    }

    /// What a person reads above the output.
    pub(crate) fn text(&self, usual_shell: Option<&Shell>) -> String {
        match self.shell.as_ref().or(usual_shell).filter(|_| self.in_shell) {
            Some(shell) => shell.line(&self.program, &self.args),
            None => std::iter::once(&self.program).chain(&self.args).map(|word| word.text.as_str()).collect::<Vec<_>>().join(" "),
        }
    }

    /// The line that does the same in this shell.
    fn line(&self, shell: &Shell) -> String {
        if self.in_shell || !self.args.is_empty() {
            return shell.line(&self.program, &self.args);
        }
        // Without arguments the line would be taken as it is, and a path may have a space.
        let quoting = self.program.text.contains([' ', '\t']).then_some(Quoting::Strong);
        shell.line(&Word { text: self.program.text.clone(), quoting }, &[])
    }

    pub(crate) fn program(&self, project: &Path, usual_shell: Option<&Shell>) -> Result<Program, String> {
        let folder = self.folder(project);
        let places = places(project);
        let (mut program, search) = if self.in_shell {
            let mut shell = self.shell.as_ref().or(usual_shell).ok_or("there is no shell")?.clone();
            shell.path = self.find(&shell.path.to_string_lossy(), &folder, &places)?.0;
            // The line is as if the person typed it, so their own programs come first.
            (shell.program(&shell.line(&self.program, &self.args), project), shell_path(&places))
        } else {
            let (path, search) = self.find(&self.program.text, &folder, &places)?;
            (Program::for_project(path, project).args(self.args.iter().map(|word| &word.text)), search)
        };
        program.folder = folder;
        program = program.env("PATH", search);
        program.env.extend(self.env.iter().map(|(name, value)| (name.into(), value.as_ref().map(Into::into))));
        Ok(program)
    }

    /// The program and the PATH to start it with. A path counts from the folder of the task; a name is looked up.
    fn find(&self, program: &str, folder: &Path, places: &Places) -> Result<(PathBuf, OsString), String> {
        let in_project = |path: PathBuf| {
            let path = std::path::absolute(path).map_err(|error| format!("{program}: {error}"))?;
            Ok((path, shell_path(places)))
        };
        if Path::new(program).components().count() > 1 {
            return in_project(folder.join(program));
        }
        let own = folder.join("node_modules/.bin").join(if cfg!(windows) { format!("{program}.cmd") } else { program.to_owned() });
        if self.from_project && own.is_file() {
            return in_project(own);
        }
        let found = find_program(program, places).ok_or_else(|| format!("{program} was not found on this computer"))?;
        let search = found.path(places);
        Ok((found.file, search))
    }
}

/// The label in tasks.json, or the one of a task that was found by itself.
pub(crate) fn label_of(fields: &Map<String, Value>) -> Option<String> {
    let text = |name: &str| fields.get(name).and_then(Value::as_str);
    if let Some(label) = text("label").or(text("taskName")) {
        return Some(label.to_owned());
    }
    match text("type")? {
        "npm" => Some(match text("path").map(|path| path.trim_end_matches('/')).filter(|path| !path.is_empty()) {
            Some(path) => format!("npm: {} - {path}", text("script")?),
            None => format!("npm: {}", text("script")?),
        }),
        "cargo" => {
            let args = fields.get("args").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
            Some(std::iter::once("cargo:").chain([text("command")?]).chain(args).collect::<Vec<_>>().join(" "))
        }
        kind @ ("gulp" | "grunt" | "jake") => Some(format!("{kind}: {}", text("task")?)),
        "typescript" => {
            let action = if text("option") == Some("watch") { "watch" } else { "build" };
            Some(format!("tsc: {action} - {}", text("tsconfig")?))
        }
        _ => text("command").map(str::to_owned),
    }
}

struct ToolCommand {
    command: Map<String, Value>,
    /// The usual one.
    matcher: Vec<&'static str>,
    from_project: bool,
}

/// The command behind a task of a tool.
fn tool_command(fields: &Map<String, Value>) -> Option<ToolCommand> {
    let text = |name: &str| fields.get(name).and_then(Value::as_str);
    let more = || fields.get("args").and_then(Value::as_array).into_iter().flatten().cloned();
    let (program, args, folder, matcher) = match text("type")? {
        "npm" => {
            let manager = text("packageManager").unwrap_or("npm");
            (manager, json!(["run", text("script")?]), text("path"), vec![])
        }
        "cargo" => {
            let mut args = vec![Value::from(text("command")?)];
            args.extend(more());
            ("cargo", args.into(), None, vec!["$rustc", "$rust-panic"])
        }
        "typescript" => {
            let watch = text("option") == Some("watch");
            let mut args = vec!["-p", text("tsconfig")?];
            args.extend(watch.then_some("--watch"));
            ("tsc", json!(args), None, vec![if watch { "$tsc-watch" } else { "$tsc" }])
        }
        tool @ ("gulp" | "grunt" | "jake") => {
            let args: Vec<_> = std::iter::once(text("task")?.into()).chain(more()).collect();
            (tool, args.into(), None, vec![])
        }
        _ => return None,
    };
    let mut options = fields.get("options").and_then(Value::as_object).cloned().unwrap_or_default();
    if let Some(folder) = folder {
        options.entry("cwd").or_insert(folder.into());
    }
    let Value::Object(command) = json!({ "type": "process", "command": program, "args": args, "options": options }) else {
        return None;
    };
    Some(ToolCommand { command, matcher, from_project: !matches!(program, "cargo" | "npm" | "pnpm" | "yarn" | "bun") })
}

fn task_name(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned).or_else(|| label_of(value.as_object()?))
}

/// `"text"` or `{ "value": "text", "quoting": "strong" }`.
fn word(value: &Value) -> Result<Word, String> {
    if let Some(text) = plain(value) {
        return Ok(Word { text, quoting: None });
    }
    let text = match &value["value"] {
        Value::Array(parts) => parts.iter().filter_map(plain).collect::<Vec<_>>().join(" "),
        value => plain(value).ok_or("an argument must be a text")?,
    };
    let quoting = Option::<Quoting>::deserialize(&value["quoting"]).map_err(|error| format!("quoting: {error}"))?;
    Ok(Word { text, quoting })
}

fn plain(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(on) => Some(on.to_string()),
        _ => None,
    }
}
