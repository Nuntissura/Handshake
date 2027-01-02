use serde_json::{json, Value};

/// How a helper is started as a language server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Launch {
    /// The program itself with these arguments.
    Program(&'static [&'static str]),
    /// A PowerShell script with these arguments.
    PowerShell(&'static [&'static str]),
    /// A file that another program of the list runs, such as `python` or `dotnet`. `{work}` at the start of an argument
    /// stands for a folder of its own for each project.
    With(&'static str, &'static [&'static str]),
}

/// What marks the folder that a server works for. The nearest folder above the file counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RootMarker {
    pub file: &'static str,
    /// The file must contain this text.
    pub containing: Option<&'static str>,
}

#[derive(Debug)]
pub struct Helper {
    /// Its name in the fixed list of `handshake_dependencies`, to find it.
    pub id: &'static str,
    pub name: &'static str,
    pub launch: Launch,
    /// In order of importance: a marker counts only when those before it are nowhere above the file.
    pub root: &'static [RootMarker],
    options: fn() -> Value,
    settings: fn() -> Value,
}

impl Helper {
    /// `initializationOptions` of the protocol.
    pub fn initialization_options(&self) -> Value {
        (self.options)()
    }

    /// The settings that it asks for, by section.
    pub fn settings(&self) -> Value {
        (self.settings)()
    }
}

pub fn helper(id: &str) -> Option<&'static Helper> {
    HELPERS.iter().find(|helper| helper.id == id)
}

const fn marker(file: &'static str) -> RootMarker {
    RootMarker { file, containing: None }
}

fn nothing() -> Value {
    Value::Null
}

const PLAIN: Helper = Helper {
    id: "",
    name: "",
    launch: Launch::Program(&[]),
    root: &[],
    options: nothing,
    settings: nothing,
};

const PYTHON_ROOT: &[RootMarker] =
    &[marker("ty.toml"), marker("pyproject.toml"), marker("setup.cfg"), marker("setup.py"), marker("requirements.txt")];
const SCRIPT_ROOT: &[RootMarker] = &[marker("tsconfig.json"), marker("jsconfig.json"), marker("package.json")];

pub static HELPERS: &[Helper] = &[
    Helper {
        id: "rust-analyzer",
        name: "rust-analyzer",
        launch: Launch::Program(&[]),
        root: &[
            RootMarker { file: "Cargo.toml", containing: Some("[workspace") },
            marker("rust-project.json"),
            marker("Cargo.toml"),
        ],
        options: || json!({ "check": { "command": "clippy" } }),
        settings: || json!({ "rust-analyzer": { "check": { "command": "clippy" } } }),
        ..PLAIN
    },
    Helper {
        id: "ty",
        name: "ty",
        launch: Launch::Program(&["server"]),
        root: PYTHON_ROOT,
        ..PLAIN
    },
    Helper {
        id: "ruff",
        name: "Ruff",
        launch: Launch::Program(&["server"]),
        root: &[marker("ruff.toml"), marker(".ruff.toml"), marker("pyproject.toml")],
        ..PLAIN
    },
    Helper {
        id: "tsc",
        name: "TypeScript",
        // Only the native version 7 has a server inside. An older one on the PATH is a script, not a program.
        launch: Launch::Program(&["--lsp", "--stdio"]),
        root: SCRIPT_ROOT,
        ..PLAIN
    },
    Helper {
        id: "oxlint",
        name: "Oxlint",
        launch: Launch::Program(&["--lsp"]),
        root: &[marker(".oxlintrc.json"), marker("package.json")],
        ..PLAIN
    },
    Helper {
        id: "clangd",
        name: "clangd",
        launch: Launch::Program(&["--clang-tidy", "--header-insertion=never"]),
        root: &[marker("compile_commands.json"), marker("compile_flags.txt"), marker(".clangd"), marker("CMakeLists.txt")],
        ..PLAIN
    },
    Helper {
        id: "powershell-editor-services",
        name: "PowerShell Editor Services",
        launch: Launch::PowerShell(&[
            "-Stdio",
            "-HostName",
            "Handshake",
            "-HostProfileId",
            "Handshake",
            "-HostVersion",
            "1.0.0",
            "-LogLevel",
            "Error",
        ]),
        root: &[marker("PSScriptAnalyzerSettings.psd1")],
        ..PLAIN
    },
    Helper {
        id: "postgres-language-server",
        name: "Postgres Language Server",
        launch: Launch::Program(&["lsp-proxy"]),
        root: &[marker("postgres-language-server.jsonc")],
        ..PLAIN
    },
    Helper {
        id: "tinymist",
        name: "Tinymist",
        launch: Launch::Program(&["lsp"]),
        root: &[marker("typst.toml")],
        options: || json!({ "formatterMode": "typstyle" }),
        settings: || json!({ "formatterMode": "typstyle" }),
        ..PLAIN
    },
    Helper {
        id: "jdtls",
        name: "Eclipse JDT",
        // Its start script finds the newest of its files and the settings for this system.
        launch: Launch::With("python", &["--jvm-arg=-Xmx2G", "-data", "{work}/data", "-configuration", "{work}/configuration"]),
        root: &[
            marker("settings.gradle"),
            marker("settings.gradle.kts"),
            marker("mvnw"),
            marker("gradlew"),
            marker("pom.xml"),
            marker("build.gradle"),
            marker("build.gradle.kts"),
        ],
        ..PLAIN
    },
    Helper {
        id: "roslyn-language-server",
        name: "Roslyn",
        launch: Launch::With("dotnet", &["--stdio", "--telemetryLevel", "off", "--logLevel", "Warning"]),
        // Mostly it is the whole repository: a solution can have any name.
        root: &[marker("global.json"), marker("Directory.Build.props")],
        // It looks for the solution or the projects in its folder, at most so many.
        options: || json!({ "autoLoadProjects": 500 }),
        ..PLAIN
    },
    Helper {
        id: "gopls",
        name: "gopls",
        launch: Launch::Program(&[]),
        root: &[marker("go.work"), marker("go.mod")],
        options: || json!({ "staticcheck": true }),
        settings: || json!({ "gopls": { "staticcheck": true } }),
        ..PLAIN
    },
];
