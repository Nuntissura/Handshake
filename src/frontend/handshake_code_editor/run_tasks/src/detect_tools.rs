//! Tasks of tools whose files are programs: only the tool itself can say what is in them.

use std::fs;
use std::path::Path;
use std::time::Duration;

use handshake_code_editor_helper_process::{run_to_end, FolderTrust, RunLimits};
use serde_json::json;

use crate::detect::task;
use crate::Task;

struct Tool {
    name: &'static str,
    /// In small letters.
    files: &'static [&'static str],
    ask: &'static [&'static str],
    read: fn(&str) -> Vec<String>,
}

const TOOLS: [Tool; 3] = [
    Tool {
        name: "gulp",
        files: &[
            "gulpfile.js", "gulpfile.mjs", "gulpfile.cjs", "gulpfile.ts", "gulpfile.babel.js", "gulpfile.esm.js",
        ],
        ask: &["--tasks-simple", "--no-color"],
        read: |text| text.lines().map(str::trim).filter(|line| !line.is_empty()).map(str::to_owned).collect(),
    },
    Tool { name: "grunt", files: &["gruntfile.js", "gruntfile.coffee"], ask: &["--help", "--no-color"], read: grunt_tasks },
    Tool {
        name: "jake",
        files: &["jakefile", "jakefile.js"],
        ask: &["--tasks"],
        // `jake build     # Builds it`
        read: |text| {
            let names = text.lines().filter_map(|line| line.strip_prefix("jake ")?.split_whitespace().next());
            names.map(str::to_owned).collect()
        },
    },
];

/// The tasks of gulp, Grunt and Jake. This runs the tool, and with it code of the project, so without trust in the
/// folder the answer is empty. Problems are in the second list.
pub async fn detect_tool_tasks(folder: &Path, trust: &dyn FolderTrust) -> (Vec<Task>, Vec<String>) {
    let (mut tasks, mut problems) = (Vec::new(), Vec::new());
    if !trust.is_trusted(folder) {
        return (tasks, problems);
    }
    let files = fs::read_dir(folder).into_iter().flatten().flatten();
    let files: Vec<String> = files.map(|file| file.file_name().to_string_lossy().to_lowercase()).collect();
    for tool in TOOLS.iter().filter(|tool| files.iter().any(|file| tool.files.contains(&file.as_str()))) {
        match tool.tasks(folder, trust).await {
            Ok(found) => tasks.extend(found),
            Err(problem) => problems.push(format!("the tasks of {} were not found: {problem}", tool.name)),
        }
    }
    (tasks, problems)
}

impl Tool {
    async fn tasks(&self, folder: &Path, trust: &dyn FolderTrust) -> Result<Vec<Task>, String> {
        let question = task(json!({ "type": self.name, "task": self.ask[0], "args": self.ask[1..] }), self.name)?;
        let program = question.command.ok_or("there is no command")?.program(folder, None)?;
        // The first run of such a tool compiles the file of the project.
        let limits = RunLimits { time: Duration::from_secs(60), output_bytes: 4 * 1024 * 1024, ..RunLimits::default() };
        let output = run_to_end(&program, &[], &limits, trust).await.map_err(|error| error.to_string())?;
        let text = String::from_utf8_lossy(&output.stdout);
        let names = (self.read)(&strip_ansi_escapes::strip_str(&text));
        if names.is_empty() && output.code != Some(0) {
            let why = if output.stderr.is_empty() { text } else { String::from_utf8_lossy(&output.stderr) };
            return Err(why.trim().to_owned());
        }
        names.into_iter().map(|name| self.task(&name)).collect()
    }

    fn task(&self, name: &str) -> Result<Task, String> {
        let mut fields = json!({ "type": self.name, "task": name });
        let has = |words: &[&str]| words.iter().any(|word| name.to_lowercase().contains(word));
        if has(&["build", "compile", "watch"]) {
            fields["group"] = "build".into();
        } else if has(&["test"]) {
            fields["group"] = "test".into();
        }
        task(fields, self.name)
    }
}

/// Between these two lines stand names, right-aligned, and two spaces before the description:
/// `   uglify  Minify files. *`. A description that is too long goes on in a line that starts further to the right.
fn grunt_tasks(text: &str) -> Vec<String> {
    let lines = text.lines().skip_while(|line| !line.starts_with("Available tasks")).skip(1);
    let lines = lines.take_while(|line| !line.starts_with("Tasks run in the order specified"));
    let mut column = None;
    let mut names = Vec::new();
    for line in lines {
        let start = line.len() - line.trim_start().len();
        let Some(length) = line.trim_start().find("  ") else { continue };
        // All descriptions start in one column.
        if *column.get_or_insert(start + length) == start + length {
            names.push(line.trim_start()[..length].to_owned());
        }
    }
    names
}
