use std::fs;
use std::path::{Path, PathBuf};

use handshake_code_editor_helper_process::Program;
use serde_json::{json, Map, Value};

use crate::Endpoint;

/// A debugger that Handshake knows. It is never part of Handshake: the person installs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Adapter {
    pub id: &'static str,
    pub name: &'static str,
    pub languages: &'static [&'static str],
    /// The values of `type` in launch.json that it takes.
    pub types: &'static [&'static str],
    pub licence: &'static str,
    /// Where its makers publish it. Nothing is taken from the Visual Studio Marketplace.
    pub releases: &'static str,
    /// What must be on the computer besides the debugger itself.
    pub needs: Option<&'static str>,
}

const LLDB_TYPES: &[&str] = &["lldb", "lldb-dap", "cppdbg", "cppvsdbg"];

/// The first one that is found and takes the type is used.
pub const ADAPTERS: [Adapter; 4] = [
    Adapter {
        id: "codelldb",
        name: "CodeLLDB",
        languages: &["rust", "c", "cpp"],
        types: &["lldb"],
        licence: "MIT, with parts of LLVM under Apache-2.0 WITH LLVM-exception",
        releases: "https://github.com/vadimcn/codelldb/releases",
        needs: None,
    },
    Adapter {
        id: "lldb-dap",
        name: "LLDB",
        languages: &["rust", "c", "cpp"],
        types: LLDB_TYPES,
        licence: "Apache-2.0 WITH LLVM-exception",
        releases: "https://github.com/llvm/llvm-project/releases",
        needs: None,
    },
    Adapter {
        id: "debugpy",
        name: "debugpy",
        languages: &["python"],
        types: &["debugpy", "python"],
        licence: "MIT",
        releases: "https://pypi.org/project/debugpy/",
        needs: Some("Python"),
    },
    Adapter {
        id: "js-debug",
        name: "js-debug",
        languages: &["javascript", "javascriptreact", "typescript", "typescriptreact"],
        types: &["node", "pwa-node", "chrome", "pwa-chrome", "msedge", "pwa-msedge"],
        licence: "MIT",
        releases: "https://github.com/microsoft/vscode-js-debug/releases",
        needs: Some("Node.js"),
    },
];

/// Where to look for a debugger.
#[derive(Debug, Clone, Default)]
pub struct Places {
    /// The PATH of the person.
    pub path: std::ffi::OsString,
    /// Folders with unpacked debuggers, each in a folder with its `id`: `<folder>/js-debug/src/dapDebugServer.js`.
    pub helpers: Vec<PathBuf>,
    pub project: PathBuf,
    /// The Python of the project, for example in its `.venv`. Used for the program, and for debugpy when it is there.
    pub python: Option<PathBuf>,
}

/// A debugger on this computer.
#[derive(Debug, Clone)]
pub struct Found {
    pub adapter: &'static Adapter,
    pub endpoint: Endpoint,
    python: Option<PathBuf>,
}

/// The debuggers that take a `type` of launch.json. Empty: nobody knows this type.
pub fn adapters_for(kind: &str) -> impl Iterator<Item = &'static Adapter> + '_ {
    ADAPTERS.iter().filter(move |adapter| adapter.types.contains(&kind))
}

/// Looks for a debugger, without starting anything. Programs inside the project do not count, except its Python.
pub fn find(adapter: &'static Adapter, places: &Places) -> Option<Found> {
    let found = |endpoint, python| Some(Found { adapter, endpoint, python });
    let unpacked = |parts: &[&str]| {
        let inside = places.helpers.iter().flat_map(|folder| parts.iter().map(move |part| folder.join(adapter.id).join(part)));
        inside.into_iter().find(|path| path.is_file())
    };
    let project = &places.project;
    match adapter.id {
        "codelldb" => {
            let program = exe("codelldb");
            let path = unpacked(&[&format!("extension/adapter/{program}"), &format!("adapter/{program}")])
                .or_else(|| on_path("codelldb", places))?;
            found(Endpoint::Program(Program::for_project(path, project)), None)
        }
        "lldb-dap" => {
            let path = unpacked(&[&format!("bin/{}", exe("lldb-dap"))]).or_else(|| on_path("lldb-dap", places))?;
            found(Endpoint::Program(Program::for_project(path, project)), None)
        }
        "debugpy" => {
            let own = unpacked(&["debugpy/adapter/__main__.py"]);
            let pythons = places.python.iter().cloned().chain(all_on_path("python", places)).chain(all_on_path("python3", places));
            let (python, module) = pythons.into_iter().find_map(|python| {
                let module = own.clone().or_else(|| installed_debugpy(&python))?;
                Some((python, module))
            })?;
            let program = Program::for_project(&python, project).args([module.parent()?]);
            found(Endpoint::Program(program), Some(python))
        }
        "js-debug" => {
            let node = on_path("node", places)?;
            let server = unpacked(&["src/dapDebugServer.js"])?;
            // Port 0: the system chooses a free one, and the server prints it.
            let program = Program::for_project(node, project).args([server.as_os_str(), "0".as_ref(), "127.0.0.1".as_ref()]);
            found(Endpoint::Server(program), None)
        }
        _ => None,
    }
}

/// Makes the launch configuration one that this debugger understands. The extensions of VS Code do this there.
pub fn prepare(found: &Found, mut configuration: Map<String, Value>, project: &Path) -> Result<(Endpoint, Map<String, Value>), String> {
    let kind = configuration.get("type").and_then(Value::as_str).unwrap_or_default().to_owned();
    for field in ["pid", "processId", "port"] {
        // `${command:pickProcess}` gives a text.
        if let Some(number) = configuration.get(field).and_then(Value::as_str).and_then(|text| text.parse::<u32>().ok()) {
            configuration.insert(field.to_owned(), number.into());
        }
    }
    let mut endpoint = found.endpoint.clone();
    match found.adapter.id {
        "lldb-dap" => {
            read_env_file(&mut configuration)?;
            for_lldb_dap(&kind, &mut configuration);
        }
        "debugpy" => {
            read_env_file(&mut configuration)?;
            if let Some(python) = &found.python {
                configuration.entry("python").or_insert_with(|| json!([python.to_string_lossy()]));
            }
            if configuration.get("console").is_none_or(|console| console == "internalConsole") {
                configuration.entry("redirectOutput").or_insert(true.into());
            }
            configuration.entry("cwd").or_insert_with(|| project.to_string_lossy().into());
            // A program that waits with `debugpy.listen` is itself the debugger to talk to.
            if let (Some("attach"), Some(connect)) = (configuration.get("request").and_then(Value::as_str), configuration.get("connect")) {
                let port = connect["port"].as_u64().and_then(|port| u16::try_from(port).ok()).ok_or("`connect` has no port")?;
                endpoint = Endpoint::Address(connect["host"].as_str().unwrap_or("127.0.0.1").to_owned(), port);
            }
        }
        "js-debug" => {
            if !kind.starts_with("pwa-") {
                configuration.insert("type".to_owned(), format!("pwa-{kind}").into());
            }
            let folder = Value::from(project.to_string_lossy());
            configuration.entry("cwd").or_insert_with(|| folder.clone());
            configuration.insert("__workspaceFolder".to_owned(), folder);
        }
        _ => {}
    }
    Ok((endpoint, configuration))
}

/// Takes over the fields of CodeLLDB and of the C++ debugger of Microsoft that have another name here.
fn for_lldb_dap(kind: &str, configuration: &mut Map<String, Value>) {
    let external = configuration.remove("externalConsole") == Some(true.into());
    let console = match configuration.remove("terminal").as_ref().and_then(Value::as_str) {
        Some("external") => "externalTerminal",
        Some("integrated") => "integratedTerminal",
        Some(_) => "internalConsole",
        None if external => "externalTerminal",
        None if kind == "lldb" || kind == "cppdbg" => "integratedTerminal",
        None => "internalConsole",
    };
    if configuration.get("request").is_some_and(|request| request == "launch") {
        configuration.entry("console").or_insert(console.into());
    }
    for (theirs, ours) in [("stopAtEntry", "stopOnEntry"), ("processId", "pid")] {
        if let Some(value) = configuration.remove(theirs) {
            configuration.insert(ours.to_owned(), value);
        }
    }
    if let Some(Value::Array(list)) = configuration.remove("environment") {
        let pairs = list.iter().filter_map(|pair| Some((pair["name"].as_str()?.to_owned(), pair["value"].clone())));
        configuration.entry("env").or_insert(Value::Object(pairs.collect()));
    }
    if let Some(Value::Object(map)) = configuration.get("sourceMap") {
        let pairs: Vec<_> = map.iter().map(|(from, to)| json!([from, to])).collect();
        configuration.insert("sourceMap".to_owned(), pairs.into());
    }
}

/// `envFile`: lines of `NAME=value`. What stands in `env` wins.
fn read_env_file(configuration: &mut Map<String, Value>) -> Result<(), String> {
    let Some(Value::String(file)) = configuration.remove("envFile") else { return Ok(()) };
    let text = fs::read_to_string(&file).map_err(|error| format!("{file} cannot be read: {error}"))?;
    let env = configuration.entry("env").or_insert_with(|| json!({}));
    let Value::Object(env) = env else { return Err("`env` must be an object when there is an `envFile`".to_owned()) };
    for line in text.trim_start_matches('\u{feff}').lines() {
        let line = line.trim();
        let Some((name, value)) = line.strip_prefix("export ").unwrap_or(line).split_once('=') else { continue };
        if name.starts_with('#') {
            continue;
        }
        let value = value.trim();
        let value = match value.chars().next() {
            Some('"') => value.trim_matches('"').replace("\\n", "\n"),
            Some('\'') => value.trim_matches('\'').to_owned(),
            _ => value.to_owned(),
        };
        env.entry(name.trim()).or_insert(value.into());
    }
    Ok(())
}

fn exe(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

fn on_path(name: &str, places: &Places) -> Option<PathBuf> {
    all_on_path(name, places).next()
}

/// A folder on the PATH may be relative or in the project: a project must not choose the program that Handshake starts.
/// What a program of the Microsoft Store starts does not belong to its job in Windows and would go on after a stop.
fn all_on_path<'a>(name: &str, places: &'a Places) -> impl Iterator<Item = PathBuf> + use<'a> {
    let from_store = |path: &Path| path.components().any(|part| part.as_os_str().eq_ignore_ascii_case("WindowsApps"));
    let found = which::which_in_global(exe(name), Some(&places.path)).into_iter().flatten();
    found.filter(move |path| {
        path.is_absolute() && !path.starts_with(&places.project) && !(cfg!(windows) && from_store(path))
    })
}

/// debugpy among the modules of this Python, without starting it.
fn installed_debugpy(python: &Path) -> Option<PathBuf> {
    let folder = python.parent()?;
    // On Windows python.exe stands above its modules, and in a virtual environment beside the folder with them.
    let mut modules = vec![folder.join("Lib/site-packages"), folder.join("../Lib/site-packages")];
    let versions = fs::read_dir(folder.join("../lib")).into_iter().flatten().flatten();
    modules.extend(versions.map(|version| version.path().join("site-packages")));
    modules.into_iter().map(|folder| folder.join("debugpy/adapter/__main__.py")).find(|path| path.is_file())
}
