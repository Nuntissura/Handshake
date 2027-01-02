//! The one table of languages: how a file is recognised, how it is coloured, how it is commented and what typing
//! in it does. A new language is one more row.

use crate::grammars::{self, Grammar};
use crate::scan::{Keys, Words};

/// The marks around a comment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Comments {
    /// Marks that make the rest of a line a comment. The first one is used for writing.
    pub line: &'static [&'static str],
    pub block: Option<(&'static str, &'static str)>,
}

/// After what a new line goes one step deeper. An open bracket counts in every language.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Deeper {
    Brackets,
    /// A colon at the end of the line.
    Colon,
    /// One of these words at the end of the line.
    Words(&'static [&'static str]),
    /// An opening tag at the end of the line.
    Tags,
}

/// Which tags close themselves and share their name with the tag at the other end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tags {
    None,
    /// Names count in any case, and some elements have no end.
    Html,
    Xml,
    /// Tags between code.
    Jsx,
}

pub(crate) enum Colours {
    None,
    Grammar(&'static Grammar),
    /// Without a tree-sitter grammar: comments, strings, numbers and these words.
    Words(Words),
}

pub struct Language {
    /// Empty for plain text.
    pub id: &'static str,
    pub label: &'static str,
    pub extensions: &'static [&'static str],
    /// Whole file names, in small letters.
    pub file_names: &'static [&'static str],
    pub comments: Comments,
    /// Marks around a string that also close themselves while typing.
    pub quotes: &'static str,
    /// Marks whose string goes on over the end of a line.
    pub long_quotes: &'static [&'static str],
    /// Further marks that are put around a selection when typed.
    pub surround: &'static str,
    pub deeper: Deeper,
    pub tags: Tags,
    /// Lines that are moved or pasted take the indent of their new place.
    pub reindent: bool,
    pub(crate) colours: Colours,
    /// The scope of the TextMate grammar that replaces the colours of the word scan.
    pub(crate) textmate: Option<&'static str>,
}

const PLAIN: Language = Language {
    id: "",
    label: "Plain Text",
    extensions: &["txt", "text"],
    file_names: &[],
    comments: NO_COMMENTS,
    quotes: "",
    long_quotes: &[],
    surround: "\"'`",
    deeper: Deeper::Brackets,
    tags: Tags::None,
    reindent: false,
    colours: Colours::None,
    textmate: None,
};

const NO_COMMENTS: Comments = Comments {
    line: &[],
    block: None,
};
const SLASHES: Comments = Comments {
    line: &["//"],
    block: Some(("/*", "*/")),
};
const HASH: Comments = Comments {
    line: &["#"],
    block: None,
};
const PERCENT: Comments = Comments {
    line: &["%"],
    block: None,
};
const MARKUP: Comments = Comments {
    line: &[],
    block: Some(("<!--", "-->")),
};

/// A language that looks like C.
const BRACES: Language = Language {
    extensions: &[],
    comments: SLASHES,
    quotes: "\"'",
    surround: "`",
    reindent: true,
    ..PLAIN
};

const WORDS: Words = Words {
    words: &[],
    any_case: false,
    keys: Keys::None,
    markup: false,
    commands: false,
};

static LANGUAGES: &[Language] = &[
    PLAIN,
    Language {
        id: "rust",
        label: "Rust",
        extensions: &["rs"],
        long_quotes: &["\""],
        // A lone ' is a lifetime.
        quotes: "\"",
        surround: "'",
        colours: Colours::Grammar(&grammars::RUST),
        ..BRACES
    },
    Language {
        id: "javascript",
        label: "JavaScript",
        extensions: &["js", "jsx", "mjs", "cjs"],
        long_quotes: &["`"],
        quotes: "\"'`",
        deeper: Deeper::Tags,
        tags: Tags::Jsx,
        colours: Colours::Grammar(&grammars::JAVASCRIPT),
        ..BRACES
    },
    Language {
        id: "typescript",
        label: "TypeScript",
        extensions: &["ts", "mts", "cts"],
        long_quotes: &["`"],
        quotes: "\"'`",
        colours: Colours::Grammar(&grammars::TYPESCRIPT),
        ..BRACES
    },
    Language {
        id: "typescriptreact",
        label: "TypeScript JSX",
        extensions: &["tsx"],
        long_quotes: &["`"],
        quotes: "\"'`",
        deeper: Deeper::Tags,
        tags: Tags::Jsx,
        colours: Colours::Grammar(&grammars::TSX),
        ..BRACES
    },
    Language {
        id: "python",
        label: "Python",
        extensions: &["py", "pyi", "pyw"],
        long_quotes: &["\"\"\"", "'''"],
        comments: HASH,
        quotes: "\"'",
        deeper: Deeper::Colon,
        reindent: true,
        colours: Colours::Grammar(&grammars::PYTHON),
        ..PLAIN
    },
    Language {
        id: "json",
        label: "JSON",
        extensions: &[
            "json",
            "jsonc",
            "json5",
            "jsonl",
            "ndjson",
            "webmanifest",
            "code-workspace",
            "code-snippets",
        ],
        quotes: "\"",
        colours: Colours::Grammar(&grammars::JSON),
        ..BRACES
    },
    Language {
        id: "html",
        label: "HTML",
        extensions: &["html", "htm", "xhtml"],
        long_quotes: &["\"", "'"],
        comments: MARKUP,
        quotes: "\"'",
        surround: "<`",
        deeper: Deeper::Tags,
        tags: Tags::Html,
        reindent: true,
        colours: Colours::Grammar(&grammars::HTML),
        ..PLAIN
    },
    Language {
        id: "css",
        label: "CSS",
        extensions: &["css"],
        comments: Comments {
            line: &[],
            block: Some(("/*", "*/")),
        },
        colours: Colours::Grammar(&grammars::CSS),
        ..BRACES
    },
    Language {
        id: "c",
        label: "C",
        extensions: &["c"],
        colours: Colours::Grammar(&grammars::C),
        ..BRACES
    },
    Language {
        id: "cpp",
        label: "C++",
        extensions: &["cpp", "cc", "cxx", "h", "hpp", "hh", "hxx", "ipp", "inl"],
        colours: Colours::Grammar(&grammars::CPP),
        ..BRACES
    },
    Language {
        id: "yaml",
        label: "YAML",
        extensions: &["yaml", "yml"],
        long_quotes: &["\"", "'"],
        file_names: &[".clang-format", ".clang-tidy"],
        comments: HASH,
        quotes: "\"'",
        deeper: Deeper::Colon,
        colours: Colours::Grammar(&grammars::YAML),
        ..PLAIN
    },
    Language {
        id: "toml",
        label: "TOML",
        extensions: &["toml"],
        long_quotes: &["\"\"\"", "'''"],
        file_names: &["cargo.lock", "poetry.lock", "uv.lock"],
        comments: HASH,
        quotes: "\"'",
        colours: Colours::Grammar(&grammars::TOML),
        ..PLAIN
    },
    Language {
        id: "powershell",
        label: "PowerShell",
        extensions: &["ps1", "psm1", "psd1"],
        long_quotes: &["\"", "'"],
        comments: Comments {
            line: &["#"],
            block: Some(("<#", "#>")),
        },
        quotes: "\"'",
        reindent: true,
        colours: Colours::Grammar(&grammars::POWERSHELL),
        ..PLAIN
    },
    Language {
        id: "markdown",
        label: "Markdown",
        extensions: &["md", "markdown", "mdown", "mkd", "jmd"],
        comments: MARKUP,
        surround: "\"'`*_~<",
        colours: Colours::Grammar(&grammars::MARKDOWN),
        ..PLAIN
    },
    Language {
        id: "sql",
        label: "SQL",
        extensions: &["sql"],
        long_quotes: &["'", "\""],
        comments: Comments {
            line: &["--"],
            block: Some(("/*", "*/")),
        },
        quotes: "\"'`",
        colours: Colours::Grammar(&grammars::SQL),
        ..PLAIN
    },
    Language {
        id: "shell",
        label: "Shell Script",
        extensions: &["sh", "bash", "zsh", "ksh"],
        long_quotes: &["\"", "'"],
        file_names: &[
            ".bashrc",
            ".bash_profile",
            ".bash_aliases",
            ".profile",
            ".zshrc",
            ".zprofile",
        ],
        comments: HASH,
        quotes: "\"'`",
        deeper: Deeper::Words(&["then", "do", "else"]),
        colours: Colours::Grammar(&grammars::BASH),
        ..PLAIN
    },
    Language {
        id: "scss",
        label: "SCSS",
        extensions: &["scss"],
        textmate: Some("source.css.scss"),
        colours: Colours::Words(Words {
            keys: Keys::Colon,
            ..WORDS
        }),
        ..BRACES
    },
    Language {
        id: "less",
        label: "Less",
        extensions: &["less"],
        textmate: Some("source.css.less"),
        colours: Colours::Words(Words {
            keys: Keys::Colon,
            ..WORDS
        }),
        ..BRACES
    },
    Language {
        id: "xml",
        label: "XML",
        extensions: &[
            "xml", "svg", "xsd", "xsl", "xslt", "xaml", "csproj", "fsproj", "vbproj", "vcxproj",
            "props", "targets", "plist", "resx", "nuspec",
        ],
        long_quotes: &["\"", "'"],
        comments: MARKUP,
        quotes: "\"'",
        surround: "<",
        deeper: Deeper::Tags,
        tags: Tags::Xml,
        reindent: true,
        colours: Colours::Grammar(&grammars::XML),
        ..PLAIN
    },
    Language {
        id: "go",
        label: "Go",
        extensions: &["go"],
        long_quotes: &["`"],
        quotes: "\"'`",
        colours: Colours::Grammar(&grammars::GO),
        ..BRACES
    },
    Language {
        id: "php",
        label: "PHP",
        extensions: &["php", "phtml"],
        long_quotes: &["\"", "'"],
        comments: Comments {
            line: &["//", "#"],
            block: Some(("/*", "*/")),
        },
        colours: Colours::Grammar(&grammars::PHP),
        ..BRACES
    },
    Language {
        id: "java",
        label: "Java",
        extensions: &["java"],
        long_quotes: &["\"\"\""],
        colours: Colours::Grammar(&grammars::JAVA),
        ..BRACES
    },
    Language {
        id: "csharp",
        label: "C#",
        extensions: &["cs", "csx"],
        long_quotes: &["\"\"\""],
        colours: Colours::Grammar(&grammars::CSHARP),
        ..BRACES
    },
    Language {
        id: "swift",
        label: "Swift",
        extensions: &["swift"],
        long_quotes: &["\"\"\""],
        quotes: "\"",
        surround: "'`",
        colours: Colours::Grammar(&grammars::SWIFT),
        ..BRACES
    },
    Language {
        id: "dart",
        label: "Dart",
        extensions: &["dart"],
        long_quotes: &["\"\"\"", "'''"],
        colours: Colours::Grammar(&grammars::DART),
        ..BRACES
    },
    Language {
        id: "ruby",
        label: "Ruby",
        extensions: &["rb", "rake", "gemspec", "ru"],
        long_quotes: &["\"", "'"],
        file_names: &["gemfile", "rakefile", "podfile", "vagrantfile", "fastfile"],
        comments: HASH,
        quotes: "\"'`",
        deeper: Deeper::Words(&["do", "then", "else", "begin", "ensure", "rescue"]),
        colours: Colours::Grammar(&grammars::RUBY),
        ..PLAIN
    },
    Language {
        id: "lua",
        label: "Lua",
        extensions: &["lua"],
        comments: Comments {
            line: &["--"],
            block: Some(("--[[", "]]")),
        },
        quotes: "\"'",
        deeper: Deeper::Words(&["do", "then", "else", "repeat"]),
        colours: Colours::Grammar(&grammars::LUA),
        ..PLAIN
    },
    Language {
        id: "perl",
        label: "Perl",
        extensions: &["pl", "pm"],
        long_quotes: &["\"", "'"],
        comments: HASH,
        quotes: "\"'`",
        reindent: true,
        textmate: Some("source.perl"),
        colours: Colours::Words(Words {
            words: &[
                "and", "cmp", "continue", "die", "do", "else", "elsif", "eq", "for", "foreach",
                "ge", "gt", "if", "last", "le", "local", "lt", "my", "ne", "next", "no", "not",
                "or", "our", "package", "redo", "require", "return", "sub", "undef", "unless",
                "until", "use", "while", "xor",
            ],
            ..WORDS
        }),
        ..PLAIN
    },
    Language {
        id: "r",
        label: "R",
        extensions: &["r", "rprofile"],
        long_quotes: &["\"", "'"],
        comments: HASH,
        quotes: "\"'",
        reindent: true,
        colours: Colours::Grammar(&grammars::R),
        ..PLAIN
    },
    Language {
        id: "ini",
        label: "Ini",
        extensions: &["ini", "cfg", "conf"],
        file_names: &[".editorconfig", ".gitconfig", ".gitmodules"],
        comments: Comments {
            line: &[";", "#"],
            block: None,
        },
        quotes: "\"'",
        colours: Colours::Grammar(&grammars::INI),
        ..PLAIN
    },
    Language {
        id: "bat",
        label: "Batch",
        extensions: &["bat", "cmd"],
        comments: Comments {
            line: &["@REM ", "REM ", "::"],
            block: None,
        },
        quotes: "\"",
        colours: Colours::Grammar(&grammars::BATCH),
        ..PLAIN
    },
    Language {
        id: "dockerfile",
        label: "Dockerfile",
        extensions: &["dockerfile", "containerfile"],
        file_names: &["dockerfile", "containerfile"],
        comments: HASH,
        quotes: "\"'",
        colours: Colours::Grammar(&grammars::CONTAINERFILE),
        ..PLAIN
    },
    Language {
        id: "makefile",
        label: "Makefile",
        extensions: &["mk", "mak"],
        file_names: &["makefile", "gnumakefile"],
        comments: HASH,
        quotes: "\"'",
        colours: Colours::Grammar(&grammars::MAKE),
        ..PLAIN
    },
    Language {
        id: "objective-c",
        label: "Objective-C",
        extensions: &["m", "mm"],
        colours: Colours::Grammar(&grammars::OBJC),
        ..BRACES
    },
    Language {
        id: "cuda",
        label: "CUDA C++",
        extensions: &["cu", "cuh"],
        colours: Colours::Grammar(&grammars::CUDA),
        ..BRACES
    },
    Language {
        id: "hlsl",
        label: "HLSL",
        extensions: &[
            "hlsl", "hlsli", "fx", "fxh", "vsh", "psh", "cginc", "compute",
        ],
        quotes: "\"",
        colours: Colours::Grammar(&grammars::HLSL),
        ..BRACES
    },
    Language {
        id: "groovy",
        label: "Groovy",
        extensions: &["groovy", "gvy", "gradle", "jenkinsfile", "nf"],
        file_names: &["jenkinsfile"],
        long_quotes: &["\"\"\"", "'''"],
        textmate: Some("source.groovy"),
        colours: Colours::Words(Words {
            words: &[
                "abstract",
                "as",
                "assert",
                "boolean",
                "break",
                "byte",
                "case",
                "catch",
                "char",
                "class",
                "continue",
                "def",
                "default",
                "do",
                "double",
                "else",
                "enum",
                "extends",
                "false",
                "final",
                "finally",
                "float",
                "for",
                "if",
                "implements",
                "import",
                "in",
                "instanceof",
                "int",
                "interface",
                "long",
                "native",
                "new",
                "null",
                "package",
                "private",
                "protected",
                "public",
                "record",
                "return",
                "sealed",
                "short",
                "static",
                "strictfp",
                "super",
                "switch",
                "synchronized",
                "this",
                "throw",
                "throws",
                "trait",
                "transient",
                "true",
                "try",
                "var",
                "void",
                "volatile",
                "while",
                "yield",
            ],
            ..WORDS
        }),
        ..BRACES
    },
    Language {
        id: "fsharp",
        label: "F#",
        extensions: &["fs", "fsx", "fsscript"],
        comments: Comments {
            line: &["//"],
            block: Some(("(*", "*)")),
        },
        quotes: "\"",
        long_quotes: &["\""],
        surround: "`",
        deeper: Deeper::Words(&["then", "else", "do", "with", "try", "finally"]),
        colours: Colours::Grammar(&grammars::FSHARP),
        ..PLAIN
    },
    Language {
        id: "fsharp-signature",
        label: "F# Signature",
        extensions: &["fsi"],
        comments: Comments {
            line: &["//"],
            block: Some(("(*", "*)")),
        },
        quotes: "\"",
        colours: Colours::Grammar(&grammars::FSHARP_SIGNATURE),
        ..PLAIN
    },
    Language {
        id: "julia",
        label: "Julia",
        extensions: &["jl"],
        comments: Comments {
            line: &["#"],
            block: Some(("#=", "=#")),
        },
        quotes: "\"`",
        long_quotes: &["\""],
        surround: "'",
        deeper: Deeper::Words(&["begin", "else", "do", "try", "finally", "quote"]),
        colours: Colours::Grammar(&grammars::JULIA),
        ..PLAIN
    },
    Language {
        id: "clojure",
        label: "Clojure",
        extensions: &["clj", "cljs", "cljc", "cljx", "clojure", "edn"],
        comments: Comments {
            line: &[";;", ";"],
            block: None,
        },
        quotes: "\"",
        long_quotes: &["\""],
        surround: "",
        colours: Colours::Grammar(&grammars::CLOJURE),
        ..PLAIN
    },
    Language {
        id: "diff",
        label: "Diff",
        extensions: &["diff", "patch", "rej"],
        comments: HASH,
        colours: Colours::Grammar(&grammars::DIFF),
        ..PLAIN
    },
    Language {
        id: "restructuredtext",
        label: "reStructuredText",
        extensions: &["rst"],
        comments: Comments {
            line: &[".. "],
            block: None,
        },
        surround: "\"'`*",
        colours: Colours::Grammar(&grammars::RST),
        ..PLAIN
    },
    Language {
        id: "properties",
        label: "Properties",
        extensions: &["properties"],
        file_names: &[".npmrc"],
        comments: HASH,
        quotes: "\"'",
        colours: Colours::Grammar(&grammars::PROPERTIES),
        ..PLAIN
    },
    Language {
        id: "dotenv",
        label: "Environment Variables",
        extensions: &["env"],
        file_names: &[
            ".env",
            ".env.local",
            ".env.example",
            ".env.development",
            ".env.production",
            ".env.test",
        ],
        comments: HASH,
        quotes: "\"'",
        textmate: Some("source.dotenv"),
        colours: Colours::Words(Words {
            words: &["export", "true", "false"],
            keys: Keys::Equals,
            ..WORDS
        }),
        ..PLAIN
    },
    Language {
        id: "ignore",
        label: "Ignore",
        extensions: &["gitignore", "dockerignore"],
        file_names: &[
            ".gitignore",
            ".dockerignore",
            ".npmignore",
            ".ignore",
            ".prettierignore",
            ".eslintignore",
        ],
        comments: HASH,
        textmate: Some("source.ignore"),
        colours: Colours::Words(WORDS),
        ..PLAIN
    },
    Language {
        id: "git-commit",
        label: "Git Commit Message",
        extensions: &[],
        file_names: &["commit_editmsg", "merge_msg"],
        comments: HASH,
        textmate: Some("text.git-commit"),
        colours: Colours::Words(WORDS),
        ..PLAIN
    },
    Language {
        id: "git-rebase",
        label: "Git Rebase Message",
        extensions: &[],
        file_names: &["git-rebase-todo"],
        comments: HASH,
        textmate: Some("text.git-rebase"),
        colours: Colours::Words(Words {
            words: &[
                "pick",
                "reword",
                "edit",
                "squash",
                "fixup",
                "exec",
                "break",
                "drop",
                "label",
                "reset",
                "merge",
                "update-ref",
            ],
            ..WORDS
        }),
        ..PLAIN
    },
    Language {
        id: "wat",
        label: "WebAssembly Text Format",
        extensions: &["wat", "wast"],
        quotes: "\"",
        comments: Comments {
            line: &[";;"],
            block: Some(("(;", ";)")),
        },
        colours: Colours::Words(Words {
            words: &[
                "module", "type", "func", "param", "result", "local", "global", "memory", "table", "elem", "data",
                "start", "import", "export", "offset", "mut", "block", "loop", "if", "then", "else", "end", "br",
                "br_if", "br_table", "return", "call", "call_indirect", "drop", "select", "unreachable", "nop", "get",
                "set", "tee", "size", "grow", "const", "i32", "i64", "f32", "f64", "v128", "funcref", "externref",
            ],
            ..WORDS
        }),
        ..PLAIN
    },
    Language {
        id: "search-result",
        label: "Search Result",
        extensions: &["code-search"],
        comments: HASH,
        colours: Colours::Words(WORDS),
        ..PLAIN
    },
    Language {
        id: "log",
        label: "Log",
        extensions: &["log"],
        quotes: "\"",
        textmate: Some("text.log"),
        colours: Colours::Words(Words {
            words: &[
                "trace",
                "debug",
                "verbose",
                "info",
                "information",
                "notice",
                "warn",
                "warning",
                "error",
                "err",
                "fail",
                "failed",
                "failure",
                "fatal",
                "critical",
                "panic",
                "exception",
                "true",
                "false",
                "null",
            ],
            any_case: true,
            ..WORDS
        }),
        ..PLAIN
    },
    Language {
        id: "vb",
        label: "Visual Basic",
        extensions: &["vb", "vbs", "bas", "brs"],
        comments: Comments {
            line: &["'", "REM "],
            block: None,
        },
        quotes: "\"",
        deeper: Deeper::Words(&["Then", "Else", "Try", "Finally", "Do", "Get"]),
        textmate: Some("source.asp.vb.net"),
        colours: Colours::Words(Words {
            words: &[
                "addhandler",
                "addressof",
                "and",
                "andalso",
                "as",
                "async",
                "await",
                "boolean",
                "byref",
                "byte",
                "byval",
                "call",
                "case",
                "catch",
                "char",
                "class",
                "const",
                "continue",
                "ctype",
                "date",
                "decimal",
                "declare",
                "default",
                "delegate",
                "dim",
                "directcast",
                "do",
                "double",
                "each",
                "else",
                "elseif",
                "end",
                "enum",
                "erase",
                "error",
                "event",
                "exit",
                "false",
                "finally",
                "for",
                "friend",
                "function",
                "get",
                "gettype",
                "global",
                "goto",
                "handles",
                "if",
                "implements",
                "imports",
                "in",
                "inherits",
                "integer",
                "interface",
                "is",
                "isnot",
                "let",
                "lib",
                "like",
                "long",
                "loop",
                "me",
                "mod",
                "module",
                "mustinherit",
                "mustoverride",
                "mybase",
                "myclass",
                "namespace",
                "narrowing",
                "new",
                "next",
                "not",
                "nothing",
                "notinheritable",
                "notoverridable",
                "object",
                "of",
                "on",
                "operator",
                "option",
                "optional",
                "or",
                "orelse",
                "overloads",
                "overridable",
                "overrides",
                "paramarray",
                "partial",
                "private",
                "property",
                "protected",
                "public",
                "raiseevent",
                "readonly",
                "redim",
                "removehandler",
                "resume",
                "return",
                "sbyte",
                "select",
                "set",
                "shadows",
                "shared",
                "short",
                "single",
                "static",
                "step",
                "stop",
                "string",
                "structure",
                "sub",
                "synclock",
                "then",
                "throw",
                "to",
                "true",
                "try",
                "trycast",
                "typeof",
                "uinteger",
                "ulong",
                "ushort",
                "using",
                "variant",
                "wend",
                "when",
                "while",
                "widening",
                "with",
                "withevents",
                "writeonly",
                "xor",
                "yield",
            ],
            any_case: true,
            ..WORDS
        }),
        ..PLAIN
    },
    Language {
        id: "razor",
        label: "ASP.NET Razor",
        extensions: &["cshtml", "razor"],
        comments: Comments {
            line: &[],
            block: Some(("@*", "*@")),
        },
        quotes: "\"'",
        long_quotes: &["\"", "'"],
        surround: "<`",
        deeper: Deeper::Tags,
        tags: Tags::Html,
        textmate: Some("text.html.cshtml"),
        colours: Colours::Words(Words {
            markup: true,
            ..WORDS
        }),
        ..PLAIN
    },
    Language {
        id: "handlebars",
        label: "Handlebars",
        extensions: &["handlebars", "hbs", "hjs"],
        comments: Comments {
            line: &[],
            block: Some(("{{!--", "--}}")),
        },
        quotes: "\"'",
        long_quotes: &["\"", "'"],
        surround: "<`",
        deeper: Deeper::Tags,
        tags: Tags::Html,
        textmate: Some("text.html.handlebars"),
        colours: Colours::Words(Words {
            markup: true,
            ..WORDS
        }),
        ..PLAIN
    },
    Language {
        id: "pug",
        label: "Pug",
        extensions: &["pug", "jade"],
        comments: Comments {
            line: &["//"],
            block: None,
        },
        quotes: "\"'",
        textmate: Some("text.pug"),
        colours: Colours::Words(Words {
            words: &[
                "append", "block", "case", "default", "doctype", "each", "else", "extends", "for",
                "if", "in", "include", "mixin", "prepend", "unless", "when", "while",
            ],
            ..WORDS
        }),
        ..PLAIN
    },
    Language {
        id: "coffeescript",
        label: "CoffeeScript",
        extensions: &["coffee", "cson", "iced"],
        comments: Comments {
            line: &["#"],
            block: Some(("###", "###")),
        },
        quotes: "\"'`",
        long_quotes: &["\"", "'"],
        deeper: Deeper::Words(&["then", "else", "try", "finally", "loop"]),
        textmate: Some("source.coffee"),
        colours: Colours::Words(Words {
            words: &[
                "and",
                "await",
                "break",
                "by",
                "catch",
                "class",
                "continue",
                "debugger",
                "delete",
                "do",
                "else",
                "export",
                "extends",
                "false",
                "finally",
                "for",
                "if",
                "import",
                "in",
                "instanceof",
                "is",
                "isnt",
                "loop",
                "new",
                "no",
                "not",
                "null",
                "of",
                "off",
                "on",
                "or",
                "return",
                "super",
                "switch",
                "then",
                "this",
                "throw",
                "true",
                "try",
                "typeof",
                "undefined",
                "unless",
                "until",
                "when",
                "while",
                "yes",
                "yield",
            ],
            ..WORDS
        }),
        ..PLAIN
    },
    Language {
        id: "latex",
        label: "LaTeX",
        extensions: &["tex", "ltx", "ctx", "sty", "cls"],
        comments: PERCENT,
        surround: "\"'`$",
        textmate: Some("text.tex.latex"),
        colours: Colours::Words(Words {
            commands: true,
            ..WORDS
        }),
        ..PLAIN
    },
    Language {
        id: "bibtex",
        label: "BibTeX",
        extensions: &["bib"],
        comments: PERCENT,
        quotes: "\"",
        long_quotes: &["\""],
        textmate: Some("text.bibtex"),
        colours: Colours::Words(Words {
            commands: true,
            keys: Keys::Equals,
            ..WORDS
        }),
        ..PLAIN
    },
    Language {
        id: "shaderlab",
        label: "ShaderLab",
        extensions: &["shader"],
        quotes: "\"",
        textmate: Some("source.shaderlab"),
        colours: Colours::Words(Words {
            words: &[
                "blend",
                "blendop",
                "bool",
                "break",
                "category",
                "cbuffer",
                "cgend",
                "cginclude",
                "cgprogram",
                "colormask",
                "const",
                "continue",
                "cull",
                "customeditor",
                "discard",
                "do",
                "else",
                "endhlsl",
                "fallback",
                "fixed",
                "fixed2",
                "fixed3",
                "fixed4",
                "float",
                "float2",
                "float3",
                "float4",
                "float4x4",
                "for",
                "grabpass",
                "half",
                "half2",
                "half3",
                "half4",
                "hlslinclude",
                "hlslprogram",
                "if",
                "in",
                "inout",
                "int",
                "lighting",
                "lod",
                "name",
                "offset",
                "out",
                "pass",
                "properties",
                "return",
                "sampler2d",
                "shader",
                "stencil",
                "struct",
                "subshader",
                "tags",
                "uniform",
                "usepass",
                "void",
                "while",
                "zclip",
                "ztest",
                "zwrite",
            ],
            any_case: true,
            ..WORDS
        }),
        ..BRACES
    },
    Language {
        id: "raku",
        label: "Raku",
        extensions: &["raku", "rakumod", "rakutest", "p6", "pl6", "pm6", "nqp"],
        comments: HASH,
        quotes: "\"'",
        long_quotes: &["\"", "'"],
        reindent: true,
        textmate: Some("source.perl.6"),
        colours: Colours::Words(Words {
            words: &[
                "and", "but", "class", "default", "die", "does", "do", "else", "elsif", "enum",
                "False", "for", "gather", "given", "grammar", "has", "if", "is", "last", "let",
                "loop", "method", "module", "multi", "my", "next", "not", "or", "our", "package",
                "proto", "regex", "repeat", "return", "returns", "role", "rule", "self", "sub",
                "subset", "take", "token", "True", "try", "unit", "unless", "until", "use", "when",
                "where", "while", "with", "without",
            ],
            ..WORDS
        }),
        ..PLAIN
    },
];

impl std::fmt::Debug for Language {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("Language")
            .field(&self.label)
            .finish()
    }
}

impl Language {
    /// Every language, plain text first.
    pub fn all() -> &'static [Language] {
        LANGUAGES
    }

    pub fn plain() -> &'static Language {
        &LANGUAGES[0]
    }

    pub fn by_id(id: &str) -> Option<&'static Language> {
        LANGUAGES.iter().find(|language| language.id == id)
    }

    /// `extension` without the dot, in any case.
    pub fn by_extension(extension: &str) -> Option<&'static Language> {
        let extension = extension.to_ascii_lowercase();
        LANGUAGES
            .iter()
            .find(|language| language.extensions.contains(&extension.as_str()))
    }

    /// By the whole file name, then by the extension.
    pub fn by_path(path: &str) -> Option<&'static Language> {
        let name = path
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(path)
            .to_ascii_lowercase();
        let by_name = LANGUAGES
            .iter()
            .find(|language| language.file_names.contains(&name.as_str()));
        by_name.or_else(|| match name.rsplit_once('.') {
            Some((stem, extension)) if !stem.is_empty() => Self::by_extension(extension),
            _ => None,
        })
    }

    /// By what people write behind the fence of a code block: an id, an extension or a name.
    pub(crate) fn by_any_name(name: &str) -> Option<&'static Language> {
        let named =
            |language: &&Language| !name.is_empty() && language.label.eq_ignore_ascii_case(name);
        Self::by_id(&name.to_ascii_lowercase())
            .or_else(|| Self::by_extension(name))
            .or_else(|| LANGUAGES.iter().find(named))
    }

    pub(crate) fn grammar(&self) -> Option<&'static Grammar> {
        match self.colours {
            Colours::Grammar(grammar) => Some(grammar),
            _ => None,
        }
    }
}
