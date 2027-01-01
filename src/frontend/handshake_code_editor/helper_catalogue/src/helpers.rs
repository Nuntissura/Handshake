use serde_json::{json, Value};

/// How a helper is started as a language server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Launch {
    /// The program itself with these arguments.
    Program(&'static [&'static str]),
    /// A PowerShell script with these arguments.
    PowerShell(&'static [&'static str]),
    /// It is no language server; who uses it knows how to start it.
    Other,
}

/// What marks the folder that a server works for. The nearest folder above the file counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RootMarker {
    pub file: &'static str,
    /// The file must contain this text.
    pub containing: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Archive {
    Zip,
    TarGz,
    /// The download is the program.
    None,
}

/// One fixed release for Windows on x64, from the page of its maker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Release {
    pub version: &'static str,
    pub url: &'static str,
    pub sha256: &'static str,
    pub bytes: u64,
    pub archive: Archive,
}

#[derive(Debug)]
pub struct Helper {
    pub id: &'static str,
    pub name: &'static str,
    /// The page of its maker.
    pub home: &'static str,
    pub licence: &'static str,
    /// What else must be on the computer.
    pub needs: &'static str,
    /// The program, script or start file, without `.exe`.
    pub file: &'static str,
    /// Folders to look in besides the PATH: an environment variable and a folder below it.
    pub folders: &'static [(&'static str, &'static str)],
    pub launch: Launch,
    /// Arguments that only print the version. Empty: it has none that is safe to run.
    pub version_args: &'static [&'static str],
    /// In order of importance: a marker counts only when those before it are nowhere above the file.
    pub root: &'static [RootMarker],
    options: fn() -> Value,
    settings: fn() -> Value,
    pub release: Option<Release>,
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
    home: "",
    licence: "",
    needs: "",
    file: "",
    folders: &[],
    launch: Launch::Other,
    version_args: &["--version"],
    root: &[],
    options: nothing,
    settings: nothing,
    release: None,
};

const PYTHON_ROOT: &[RootMarker] =
    &[marker("ty.toml"), marker("pyproject.toml"), marker("setup.cfg"), marker("setup.py"), marker("requirements.txt")];
const SCRIPT_ROOT: &[RootMarker] = &[marker("tsconfig.json"), marker("jsconfig.json"), marker("package.json")];

pub static HELPERS: &[Helper] = &[
    Helper {
        id: "rust-analyzer",
        name: "rust-analyzer",
        home: "https://github.com/rust-lang/rust-analyzer",
        licence: "MIT OR Apache-2.0",
        needs: "the Rust toolchain",
        file: "rust-analyzer",
        folders: &[("USERPROFILE", ".cargo/bin")],
        launch: Launch::Program(&[]),
        root: &[
            RootMarker { file: "Cargo.toml", containing: Some("[workspace") },
            marker("rust-project.json"),
            marker("Cargo.toml"),
        ],
        options: || json!({ "check": { "command": "clippy" } }),
        settings: || json!({ "rust-analyzer": { "check": { "command": "clippy" } } }),
        release: Some(Release {
            version: "2026-12-28",
            url: "https://github.com/rust-lang/rust-analyzer/releases/download/2026-12-28/rust-analyzer-x86_64-pc-windows-msvc.zip",
            sha256: "905b2203b3160fa88dcac0e10e69d9eb08b5827596bdd15d907f8740769c2849",
            bytes: 18169300,
            archive: Archive::Zip,
        }),
        ..PLAIN
    },
    Helper {
        id: "ty",
        name: "ty",
        home: "https://github.com/astral-sh/ty",
        licence: "MIT",
        needs: "the Python environment of the project, for its packages",
        file: "ty",
        launch: Launch::Program(&["server"]),
        root: PYTHON_ROOT,
        release: Some(Release {
            version: "1.5.0",
            url: "https://github.com/astral-sh/ty/releases/download/1.5.0/ty-x86_64-pc-windows-msvc.zip",
            sha256: "6178f2e7631fff8021a6cdcb89a0720ea5139c73a90c765988e75d6fbba5da41",
            bytes: 15869431,
            archive: Archive::Zip,
        }),
        ..PLAIN
    },
    Helper {
        id: "pyrefly",
        name: "Pyrefly",
        home: "https://github.com/facebook/pyrefly",
        licence: "MIT",
        needs: "the Python environment of the project, for its packages",
        file: "pyrefly",
        launch: Launch::Program(&["lsp"]),
        root: PYTHON_ROOT,
        release: Some(Release {
            version: "1.5.3",
            url: "https://github.com/facebook/pyrefly/releases/download/1.5.3/pyrefly-windows-x86_64.zip",
            sha256: "79500236ecce3e7100c6a5aa17a657f97e584b02393edce4b7d4a502f9692d85",
            bytes: 15938732,
            archive: Archive::Zip,
        }),
        ..PLAIN
    },
    Helper {
        id: "ruff",
        name: "Ruff",
        home: "https://github.com/astral-sh/ruff",
        licence: "MIT",
        file: "ruff",
        launch: Launch::Program(&["server"]),
        root: &[marker("ruff.toml"), marker(".ruff.toml"), marker("pyproject.toml")],
        release: Some(Release {
            version: "0.17.8",
            url: "https://github.com/astral-sh/ruff/releases/download/0.17.8/ruff-x86_64-pc-windows-msvc.zip",
            sha256: "ed862f3aa59beac013c20006dc283b2b8db9ffe2eae04d2fbe36e2ada9c2bed0",
            bytes: 10436119,
            archive: Archive::Zip,
        }),
        ..PLAIN
    },
    Helper {
        id: "tsc",
        name: "TypeScript",
        home: "https://github.com/microsoft/TypeScript",
        licence: "Apache-2.0",
        file: "tsc",
        // Only the native version 7 has a server inside. An older one on the PATH is a script, not a program.
        launch: Launch::Program(&["--lsp", "--stdio"]),
        root: SCRIPT_ROOT,
        release: Some(Release {
            version: "7.1.2",
            url: "https://github.com/microsoft/TypeScript/releases/download/v7.1.2/typescript-win32-x64.tgz",
            sha256: "8b337c0f12bdd65c6377bee8a9457e0f9ad5684d738601af0557de550f4b6b66",
            bytes: 11301666,
            archive: Archive::TarGz,
        }),
        ..PLAIN
    },
    Helper {
        id: "oxlint",
        name: "Oxlint",
        home: "https://github.com/oxc-project/oxc",
        licence: "MIT",
        file: "oxlint",
        launch: Launch::Program(&["--lsp"]),
        root: &[marker(".oxlintrc.json"), marker("package.json")],
        release: Some(Release {
            version: "1.100.0",
            url: "https://github.com/oxc-project/oxc/releases/download/oxlint_v1.100.0/oxlint-x86_64-pc-windows-msvc.zip",
            sha256: "0b79fe55dea486822cc6bf5abd77425720e0ec76638101cccec7ddf0ef1cc247",
            bytes: 6651412,
            archive: Archive::Zip,
        }),
        ..PLAIN
    },
    Helper {
        id: "clangd",
        name: "clangd",
        home: "https://github.com/clangd/clangd",
        licence: "Apache-2.0 WITH LLVM-exception",
        needs: "the headers of a C++ compiler, and compile_commands.json from the build",
        file: "clangd",
        folders: &[("ProgramFiles", "LLVM/bin")],
        launch: Launch::Program(&["--clang-tidy", "--header-insertion=never"]),
        root: &[marker("compile_commands.json"), marker("compile_flags.txt"), marker(".clangd"), marker("CMakeLists.txt")],
        release: Some(Release {
            version: "23.1.0",
            url: "https://github.com/clangd/clangd/releases/download/23.1.0/clangd-windows-23.1.0.zip",
            sha256: "23412a240756a162e7b98a282f36aa2a23a88db5ce16a0cbc4fef7253768c810",
            bytes: 29690805,
            archive: Archive::Zip,
        }),
        ..PLAIN
    },
    Helper {
        id: "powershell-editor-services",
        name: "PowerShell Editor Services",
        home: "https://github.com/PowerShell/PowerShellEditorServices",
        licence: "MIT",
        needs: "PowerShell",
        file: "Start-EditorServices.ps1",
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
        version_args: &[],
        root: &[marker("PSScriptAnalyzerSettings.psd1")],
        release: Some(Release {
            version: "4.7.0",
            url: "https://github.com/PowerShell/PowerShellEditorServices/releases/download/v4.7.0/PowerShellEditorServices.zip",
            sha256: "5084f0326cc88539e9d880b08f6c52ce5be4672bb8ecee8921e35f8895a6b9d7",
            bytes: 20484361,
            archive: Archive::Zip,
        }),
        ..PLAIN
    },
    Helper {
        id: "postgres-language-server",
        name: "Postgres Language Server",
        home: "https://github.com/supabase-community/postgres-language-server",
        licence: "MIT",
        needs: "a postgres-language-server.jsonc in the project, for a database",
        file: "postgres-language-server",
        launch: Launch::Program(&["lsp-proxy"]),
        root: &[marker("postgres-language-server.jsonc")],
        release: Some(Release {
            version: "0.28.2",
            url: "https://github.com/supabase-community/postgres-language-server/releases/download/0.28.2/postgres-language-server_x86_64-pc-windows-msvc.exe",
            sha256: "585e028278d37f373510129f216a7163afd7e340127334aa6da6ca711a446060",
            bytes: 31500288,
            archive: Archive::None,
        }),
        ..PLAIN
    },
    Helper {
        id: "tinymist",
        name: "Tinymist",
        home: "https://github.com/Myriad-Dreamin/tinymist",
        licence: "Apache-2.0",
        file: "tinymist",
        launch: Launch::Program(&["lsp"]),
        root: &[marker("typst.toml")],
        options: || json!({ "formatterMode": "typstyle" }),
        settings: || json!({ "formatterMode": "typstyle" }),
        release: Some(Release {
            version: "0.15.14",
            url: "https://github.com/Myriad-Dreamin/tinymist/releases/download/v0.15.14/tinymist-x86_64-pc-windows-msvc.zip",
            sha256: "be57e4a5776ebebc231e9562f67454bf65f77633f5c29951e9c4dba9a83a99d1",
            bytes: 30080018,
            archive: Archive::Zip,
        }),
        ..PLAIN
    },
    Helper {
        id: "codelldb",
        name: "CodeLLDB",
        home: "https://github.com/vadimcn/codelldb",
        licence: "MIT",
        file: "codelldb",
        version_args: &[],
        release: Some(Release {
            version: "1.12.3",
            url: "https://github.com/vadimcn/codelldb/releases/download/v1.12.3/codelldb-win32-x64.vsix",
            sha256: "a916e509308dac817732f63ca604a8b93ed29cd16f38a2fa9f0b64ed58e8f51a",
            bytes: 50943475,
            archive: Archive::Zip,
        }),
        ..PLAIN
    },
    Helper {
        id: "js-debug",
        name: "JavaScript Debugger",
        home: "https://github.com/microsoft/vscode-js-debug",
        licence: "MIT",
        needs: "Node.js",
        file: "dapDebugServer.js",
        version_args: &[],
        release: Some(Release {
            version: "1.151.0",
            url: "https://github.com/microsoft/vscode-js-debug/releases/download/v1.151.0/js-debug-dap-v1.151.0.tar.gz",
            sha256: "e106f4b93e28240a6d02587709c9b243b866f0fa4a2db3fc44d6e7f69bef27d4",
            bytes: 1265567,
            archive: Archive::TarGz,
        }),
        ..PLAIN
    },
];
