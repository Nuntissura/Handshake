/// Who does one kind of work for a language.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// Handshake itself, without another program.
    Own,
    /// Programs of `handshake_dependencies`, by their name; the first one that is here is used.
    Helper(&'static [&'static str]),
    /// Nobody yet, and why.
    NotNow(&'static str),
}

#[derive(Debug)]
pub struct Language {
    pub id: &'static str,
    pub completion: Route,
    /// Errors of the language itself: syntax and types.
    pub errors: Route,
    pub formatting: Route,
    /// Further rules.
    pub checking: Route,
    pub debugging: Route,
    /// The language servers that run together. Of each group the first installed one is used.
    pub servers: &'static [&'static [&'static str]],
}

pub fn language(id: &str) -> Option<&'static Language> {
    LANGUAGES.iter().find(|language| language.id == id)
}

const NO_CODE: Route = Route::NotNow("it is not run");
const NO_USE: Route = Route::NotNow("no known use");

/// A language that we only colour.
const NONE: Language = Language {
    id: "",
    completion: NO_USE,
    errors: NO_USE,
    formatting: NO_USE,
    checking: NO_USE,
    debugging: NO_USE,
    servers: &[],
};

/// A data or text language that Handshake handles itself.
const OWN: Language = Language {
    completion: Route::NotNow("the host offers words, paths and note links"),
    errors: Route::Own,
    formatting: Route::Own,
    checking: Route::NotNow("no clear need"),
    debugging: NO_CODE,
    ..NONE
};

const TSC: Route = Route::Helper(&["tsc"]);
const SCRIPT: Language = Language {
    completion: TSC,
    errors: TSC,
    formatting: TSC,
    checking: Route::Helper(&["oxlint"]),
    debugging: Route::Helper(&["js-debug"]),
    servers: &[&["tsc"], &["oxlint"]],
    ..NONE
};

const CLANGD: Route = Route::Helper(&["clangd"]);
const C: Language = Language {
    completion: CLANGD,
    errors: CLANGD,
    // clangd has clang-format and clang-tidy inside.
    formatting: CLANGD,
    checking: CLANGD,
    debugging: Route::Helper(&["codelldb"]),
    servers: &[&["clangd"]],
    ..NONE
};

const RUST_ANALYZER: Route = Route::Helper(&["rust-analyzer"]);
const PSES: Route = Route::Helper(&["powershell-editor-services"]);
/// One server does all but the debugging.
const fn by(server: &'static [&'static str]) -> Language {
    Language {
        completion: Route::Helper(server),
        errors: Route::Helper(server),
        formatting: Route::Helper(server),
        checking: Route::Helper(server),
        debugging: Route::NotNow("no debugger for it is in the list"),
        ..NONE
    }
}

/// Handshake itself, by the schema that the file names or that belongs to its name.
const BY_SCHEMA: Language = Language { completion: Route::Own, checking: Route::Own, ..OWN };

pub static LANGUAGES: &[Language] = &[
    Language {
        id: "rust",
        completion: RUST_ANALYZER,
        errors: RUST_ANALYZER,
        // It runs rustfmt and cargo clippy of the toolchain.
        formatting: RUST_ANALYZER,
        checking: RUST_ANALYZER,
        debugging: Route::Helper(&["codelldb"]),
        servers: &[&["rust-analyzer"]],
    },
    Language {
        id: "python",
        completion: Route::Helper(&["ty"]),
        errors: Route::Helper(&["ty"]),
        formatting: Route::Helper(&["ruff"]),
        checking: Route::Helper(&["ruff"]),
        debugging: Route::Helper(&["debugpy"]),
        servers: &[&["ty"], &["ruff"]],
    },
    Language { id: "javascript", ..SCRIPT },
    Language { id: "typescript", ..SCRIPT },
    Language { id: "typescriptreact", ..SCRIPT },
    Language { id: "c", ..C },
    Language { id: "cpp", ..C },
    Language {
        id: "powershell",
        completion: PSES,
        errors: PSES,
        formatting: PSES,
        checking: PSES,
        debugging: Route::NotNow("its debugger needs a named pipe"),
        servers: &[&["powershell-editor-services"]],
    },
    Language {
        id: "sql",
        completion: Route::Helper(&["postgres-language-server"]),
        errors: Route::Helper(&["postgres-language-server"]),
        formatting: Route::NotNow("the dialects differ too much for one safe formatter"),
        checking: Route::Helper(&["postgres-language-server"]),
        debugging: NO_USE,
        servers: &[&["postgres-language-server"]],
    },
    Language {
        id: "typst",
        completion: Route::Helper(&["tinymist"]),
        errors: Route::Helper(&["tinymist"]),
        formatting: Route::Helper(&["tinymist"]),
        checking: Route::Helper(&["tinymist"]),
        debugging: NO_CODE,
        servers: &[&["tinymist"]],
    },
    Language { id: "json", ..BY_SCHEMA },
    Language { id: "yaml", ..BY_SCHEMA },
    Language { id: "toml", ..OWN },
    Language { id: "markdown", ..OWN },
    Language { id: "html", ..OWN },
    Language { id: "css", ..OWN },
    Language { id: "scss", ..OWN },
    Language { id: "less", ..OWN },
    Language { id: "xml", ..OWN },
    Language { id: "java", servers: &[&["jdtls"]], ..by(&["jdtls"]) },
    Language { id: "csharp", servers: &[&["roslyn-language-server"]], ..by(&["roslyn-language-server"]) },
    Language { id: "go", servers: &[&["gopls"]], ..by(&["gopls"]) },
    Language { id: "php", ..NONE },
    Language { id: "dart", ..NONE },
    Language { id: "makefile", ..NONE },
];
