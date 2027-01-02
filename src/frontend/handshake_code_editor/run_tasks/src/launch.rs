use std::path::Path;

use serde_json::{Map, Value};

use crate::settings_file::{entries, for_this_system, inputs, read};
use crate::Input;

/// The content of `.vscode/launch.json`.
#[derive(Debug, Clone, Default)]
pub struct LaunchFile {
    pub configurations: Vec<Configuration>,
    pub compounds: Vec<Compound>,
    pub inputs: Vec<Input>,
    /// What is wrong in the file. The rest of it still works.
    pub problems: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Configuration {
    pub name: String,
    /// Which debugger: `lldb`, `debugpy`, `node`.
    pub kind: String,
    /// Connects to a program that runs already.
    pub attach: bool,
    /// A task to run before, and one for after the session.
    pub pre_task: Option<String>,
    pub post_task: Option<String>,
    /// Only for compounds, not for the list.
    pub hidden: bool,
    /// Everything as it stands in the file, with unfilled variables. Use [`questions`](crate::questions) and
    /// [`fill`](crate::fill), and then hand it to the debugger.
    pub fields: Map<String, Value>,
}

/// Several configurations that start together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compound {
    pub name: String,
    pub configurations: Vec<String>,
    /// When one ends, all end.
    pub stop_all: bool,
    pub pre_task: Option<String>,
}

impl LaunchFile {
    /// Reads it from a project folder. Without the file it is empty.
    pub fn read(folder: &Path) -> Result<Self, String> {
        let Some(fields) = read(&folder.join(".vscode").join("launch.json"))? else { return Ok(Self::default()) };
        let mut problems = Vec::new();
        Ok(Self {
            configurations: entries(fields.get("configurations"), &mut problems, |entry| {
                let fields = entry.as_object().cloned().ok_or("a configuration must be an object")?;
                Configuration::from_fields(fields)
            }),
            compounds: entries(fields.get("compounds"), &mut problems, |entry| {
                let name = entry["name"].as_str().ok_or("a compound has no name")?;
                let members = entry["configurations"].as_array().into_iter().flatten();
                Ok(Compound {
                    name: name.to_owned(),
                    // Either a name, or a name and its folder.
                    configurations: members
                        .filter_map(|member| member.as_str().or(member["name"].as_str()).map(str::to_owned))
                        .collect(),
                    stop_all: entry["stopAll"].as_bool().unwrap_or(false),
                    pre_task: task_name(entry.get("preLaunchTask")),
                })
            }),
            inputs: inputs(&fields, &mut problems),
            problems,
        })
    }

    /// The configurations of a compound, in its order.
    pub fn members(&self, compound: &Compound) -> Result<Vec<&Configuration>, String> {
        let find = |name: &String| {
            let found = self.configurations.iter().find(|configuration| configuration.name == *name);
            found.ok_or_else(|| format!("there is no configuration named {name}"))
        };
        compound.configurations.iter().map(find).collect()
    }
}

impl Configuration {
    /// From the fields of a configuration, as in the file.
    pub fn from_fields(fields: Map<String, Value>) -> Result<Self, String> {
        let fields = for_this_system(fields);
        let text = |name: &str| fields.get(name).and_then(Value::as_str).map(str::to_owned);
        let name = text("name").ok_or("a configuration has no name")?;
        let attach = match text("request").as_deref() {
            Some("launch") => false,
            Some("attach") => true,
            _ => return Err(format!("{name}: request must be launch or attach")),
        };
        Ok(Self {
            kind: text("type").ok_or_else(|| format!("{name}: there is no type"))?,
            attach,
            pre_task: task_name(fields.get("preLaunchTask")),
            post_task: task_name(fields.get("postDebugTask")),
            hidden: fields.get("presentation").is_some_and(|presentation| presentation["hidden"] == true),
            name,
            fields,
        })
    }
}

/// A label, or the description of a task that was found by itself: `{ "type": "npm", "script": "build" }`.
fn task_name(value: Option<&Value>) -> Option<String> {
    let value = value?;
    value.as_str().map(str::to_owned).or_else(|| crate::task::label_of(value.as_object()?))
}
