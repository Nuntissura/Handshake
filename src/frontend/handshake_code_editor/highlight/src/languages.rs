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

pub(crate) enum Colours {
    None,
    Grammar(&'static Grammar),
    /// Without a grammar: comments, strings, numbers and these words.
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
    /// Further marks that are put around a selection when typed.
    pub surround: &'static str,
    pub deeper: Deeper,
    pub(crate) colours: Colours,
}

const PLAIN: Language = Language {
    id: "",
    label: "Plain Text",
    extensions: &["txt", "text", "log"],
    file_names: &[],
    comments: NO_COMMENTS,
    quotes: "",
    surround: "\"'`",
    deeper: Deeper::Brackets,
    colours: Colours::None,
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
    ..PLAIN
};

const WORDS: Words = Words {
    words: &[],
    any_case: false,
    long_quotes: "",
    keys: Keys::None,
    markup: false,
};

static LANGUAGES: &[Language] = &[
    PLAIN,
    Language {
        id: "rust",
        label: "Rust",
        extensions: &["rs"],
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
        quotes: "\"'`",
        deeper: Deeper::Tags,
        colours: Colours::Grammar(&grammars::JAVASCRIPT),
        ..BRACES
    },
    Language {
        id: "typescript",
        label: "TypeScript",
        extensions: &["ts", "mts", "cts"],
        quotes: "\"'`",
        colours: Colours::Grammar(&grammars::TYPESCRIPT),
        ..BRACES
    },
    Language {
        id: "typescriptreact",
        label: "TypeScript JSX",
        extensions: &["tsx"],
        quotes: "\"'`",
        deeper: Deeper::Tags,
        colours: Colours::Grammar(&grammars::TSX),
        ..BRACES
    },
    Language {
        id: "python",
        label: "Python",
        extensions: &["py", "pyi", "pyw"],
        comments: HASH,
        quotes: "\"'",
        deeper: Deeper::Colon,
        colours: Colours::Grammar(&grammars::PYTHON),
        ..PLAIN
    },
    Language {
        id: "json",
        label: "JSON",
        extensions: &["json", "jsonc", "json5", "webmanifest", "code-workspace"],
        quotes: "\"",
        colours: Colours::Grammar(&grammars::JSON),
        ..BRACES
    },
    Language {
        id: "html",
        label: "HTML",
        extensions: &["html", "htm", "xhtml"],
        comments: MARKUP,
        quotes: "\"'",
        surround: "<`",
        deeper: Deeper::Tags,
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
        comments: Comments {
            line: &["#"],
            block: Some(("<#", "#>")),
        },
        quotes: "\"'",
        colours: Colours::Grammar(&grammars::POWERSHELL),
        ..PLAIN
    },
    Language {
        id: "markdown",
        label: "Markdown",
        extensions: &["md", "markdown", "mdown", "mkd"],
        comments: MARKUP,
        surround: "\"'`*_~<",
        colours: Colours::Grammar(&grammars::MARKDOWN),
        ..PLAIN
    },
    Language {
        id: "sql",
        label: "SQL",
        extensions: &["sql"],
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
            "xml", "svg", "xsd", "xsl", "xslt", "xaml", "csproj", "props", "targets", "plist",
            "vcxproj",
        ],
        comments: MARKUP,
        quotes: "\"'",
        surround: "<",
        deeper: Deeper::Tags,
        colours: Colours::Words(Words {
            markup: true,
            ..WORDS
        }),
        ..PLAIN
    },
    Language {
        id: "go",
        label: "Go",
        extensions: &["go"],
        quotes: "\"'`",
        colours: Colours::Words(Words {
            words: &[
                "break",
                "case",
                "chan",
                "const",
                "continue",
                "default",
                "defer",
                "else",
                "fallthrough",
                "false",
                "for",
                "func",
                "go",
                "goto",
                "if",
                "import",
                "interface",
                "iota",
                "map",
                "nil",
                "package",
                "range",
                "return",
                "select",
                "struct",
                "switch",
                "true",
                "type",
                "var",
            ],
            long_quotes: "`",
            ..WORDS
        }),
        ..BRACES
    },
    Language {
        id: "php",
        label: "PHP",
        extensions: &["php", "phtml"],
        comments: Comments {
            line: &["//", "#"],
            block: Some(("/*", "*/")),
        },
        colours: Colours::Words(Words {
            words: &[
                "abstract",
                "and",
                "array",
                "as",
                "break",
                "callable",
                "case",
                "catch",
                "class",
                "clone",
                "const",
                "continue",
                "declare",
                "default",
                "do",
                "echo",
                "else",
                "elseif",
                "empty",
                "enum",
                "extends",
                "false",
                "final",
                "finally",
                "fn",
                "for",
                "foreach",
                "function",
                "global",
                "goto",
                "if",
                "implements",
                "include",
                "include_once",
                "instanceof",
                "interface",
                "isset",
                "list",
                "match",
                "namespace",
                "new",
                "null",
                "or",
                "print",
                "private",
                "protected",
                "public",
                "readonly",
                "require",
                "require_once",
                "return",
                "static",
                "switch",
                "throw",
                "trait",
                "true",
                "try",
                "unset",
                "use",
                "var",
                "while",
                "xor",
                "yield",
            ],
            any_case: true,
            long_quotes: "\"'",
            ..WORDS
        }),
        ..BRACES
    },
    Language {
        id: "java",
        label: "Java",
        extensions: &["java"],
        colours: Colours::Words(Words {
            words: &[
                "abstract",
                "assert",
                "boolean",
                "break",
                "byte",
                "case",
                "catch",
                "char",
                "class",
                "const",
                "continue",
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
                "instanceof",
                "int",
                "interface",
                "long",
                "native",
                "new",
                "null",
                "package",
                "permits",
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
        id: "csharp",
        label: "C#",
        extensions: &["cs", "csx"],
        colours: Colours::Words(Words {
            words: &[
                "abstract",
                "as",
                "async",
                "await",
                "base",
                "bool",
                "break",
                "byte",
                "case",
                "catch",
                "char",
                "checked",
                "class",
                "const",
                "continue",
                "decimal",
                "default",
                "delegate",
                "do",
                "double",
                "else",
                "enum",
                "event",
                "explicit",
                "extern",
                "false",
                "finally",
                "fixed",
                "float",
                "for",
                "foreach",
                "get",
                "goto",
                "if",
                "implicit",
                "in",
                "init",
                "int",
                "interface",
                "internal",
                "is",
                "lock",
                "long",
                "namespace",
                "new",
                "null",
                "object",
                "operator",
                "out",
                "override",
                "params",
                "partial",
                "private",
                "protected",
                "public",
                "readonly",
                "record",
                "ref",
                "return",
                "sbyte",
                "sealed",
                "set",
                "short",
                "sizeof",
                "stackalloc",
                "static",
                "string",
                "struct",
                "switch",
                "this",
                "throw",
                "true",
                "try",
                "typeof",
                "uint",
                "ulong",
                "unchecked",
                "unsafe",
                "ushort",
                "using",
                "var",
                "virtual",
                "void",
                "volatile",
                "when",
                "where",
                "while",
                "with",
                "yield",
            ],
            ..WORDS
        }),
        ..BRACES
    },
    Language {
        id: "swift",
        label: "Swift",
        extensions: &["swift"],
        quotes: "\"",
        surround: "'`",
        colours: Colours::Words(Words {
            words: &[
                "actor",
                "any",
                "as",
                "associatedtype",
                "async",
                "await",
                "break",
                "case",
                "catch",
                "class",
                "continue",
                "default",
                "defer",
                "deinit",
                "do",
                "else",
                "enum",
                "extension",
                "fallthrough",
                "false",
                "fileprivate",
                "for",
                "func",
                "guard",
                "if",
                "import",
                "in",
                "init",
                "inout",
                "internal",
                "is",
                "let",
                "nil",
                "open",
                "operator",
                "private",
                "protocol",
                "public",
                "repeat",
                "rethrows",
                "return",
                "self",
                "some",
                "static",
                "struct",
                "subscript",
                "super",
                "switch",
                "throw",
                "throws",
                "true",
                "try",
                "typealias",
                "var",
                "where",
                "while",
            ],
            ..WORDS
        }),
        ..BRACES
    },
    Language {
        id: "dart",
        label: "Dart",
        extensions: &["dart"],
        colours: Colours::Words(Words {
            words: &[
                "abstract",
                "as",
                "assert",
                "async",
                "await",
                "base",
                "break",
                "case",
                "catch",
                "class",
                "const",
                "continue",
                "covariant",
                "default",
                "deferred",
                "do",
                "dynamic",
                "else",
                "enum",
                "export",
                "extends",
                "extension",
                "external",
                "factory",
                "false",
                "final",
                "finally",
                "for",
                "get",
                "if",
                "implements",
                "import",
                "in",
                "interface",
                "is",
                "late",
                "library",
                "mixin",
                "new",
                "null",
                "on",
                "operator",
                "part",
                "required",
                "rethrow",
                "return",
                "sealed",
                "set",
                "static",
                "super",
                "switch",
                "this",
                "throw",
                "true",
                "try",
                "typedef",
                "var",
                "void",
                "when",
                "while",
                "with",
                "yield",
            ],
            ..WORDS
        }),
        ..BRACES
    },
    Language {
        id: "ruby",
        label: "Ruby",
        extensions: &["rb", "rake", "gemspec", "ru"],
        file_names: &["gemfile", "rakefile"],
        comments: HASH,
        quotes: "\"'`",
        deeper: Deeper::Words(&["do", "then", "else", "begin", "ensure", "rescue"]),
        colours: Colours::Words(Words {
            words: &[
                "BEGIN", "END", "alias", "and", "begin", "break", "case", "class", "def",
                "defined", "do", "else", "elsif", "end", "ensure", "false", "for", "if", "in",
                "module", "next", "nil", "not", "or", "redo", "rescue", "retry", "return", "self",
                "super", "then", "true", "undef", "unless", "until", "when", "while", "yield",
            ],
            ..WORDS
        }),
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
        colours: Colours::Words(Words {
            words: &[
                "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "goto",
                "if", "in", "local", "nil", "not", "or", "repeat", "return", "then", "true",
                "until", "while",
            ],
            ..WORDS
        }),
        ..PLAIN
    },
    Language {
        id: "perl",
        label: "Perl",
        extensions: &["pl", "pm"],
        comments: HASH,
        quotes: "\"'`",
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
        comments: HASH,
        quotes: "\"'",
        colours: Colours::Words(Words {
            words: &[
                "FALSE", "Inf", "NA", "NULL", "NaN", "TRUE", "break", "else", "for", "function",
                "if", "in", "next", "repeat", "return", "while",
            ],
            ..WORDS
        }),
        ..PLAIN
    },
    Language {
        id: "ini",
        label: "Ini",
        extensions: &["ini", "cfg", "conf", "properties"],
        file_names: &[".editorconfig", ".gitconfig", ".npmrc"],
        comments: Comments {
            line: &[";", "#"],
            block: None,
        },
        quotes: "\"'",
        colours: Colours::Words(Words {
            words: &["true", "false", "on", "off", "yes", "no"],
            keys: Keys::Equals,
            ..WORDS
        }),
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
        colours: Colours::Words(Words {
            words: &[
                "call",
                "cd",
                "copy",
                "defined",
                "del",
                "do",
                "echo",
                "else",
                "endlocal",
                "equ",
                "errorlevel",
                "exist",
                "exit",
                "for",
                "geq",
                "goto",
                "gtr",
                "if",
                "in",
                "leq",
                "lss",
                "md",
                "mkdir",
                "move",
                "neq",
                "not",
                "nul",
                "off",
                "on",
                "pause",
                "popd",
                "pushd",
                "rd",
                "rmdir",
                "set",
                "setlocal",
                "shift",
                "start",
                "title",
                "type",
            ],
            any_case: true,
            ..WORDS
        }),
        ..PLAIN
    },
    Language {
        id: "dockerfile",
        label: "Dockerfile",
        extensions: &["dockerfile", "containerfile"],
        file_names: &["dockerfile", "containerfile"],
        comments: HASH,
        quotes: "\"'",
        colours: Colours::Words(Words {
            words: &[
                "ADD",
                "ARG",
                "AS",
                "CMD",
                "COPY",
                "ENTRYPOINT",
                "ENV",
                "EXPOSE",
                "FROM",
                "HEALTHCHECK",
                "LABEL",
                "ONBUILD",
                "RUN",
                "SHELL",
                "STOPSIGNAL",
                "USER",
                "VOLUME",
                "WORKDIR",
            ],
            ..WORDS
        }),
        ..PLAIN
    },
    Language {
        id: "makefile",
        label: "Makefile",
        extensions: &["mk", "mak"],
        file_names: &["makefile", "gnumakefile"],
        comments: HASH,
        quotes: "\"'",
        colours: Colours::Words(Words {
            words: &[
                "define", "else", "endef", "endif", "export", "ifdef", "ifeq", "ifndef", "ifneq",
                "include", "override", "unexport", "vpath",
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
