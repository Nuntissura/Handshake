//! Typing and the line commands keep the text: no character, line break or line gets lost.

use document_state::{EditKind, UndoQueue};
use handshake_code_editor_highlight::{HighlightSpan, Highlighter, Highlighting, Language, Poll};
use handshake_code_editor_selection::{lines::line_break, Selections};
use handshake_code_editor_typing::{Applied, Command, Indent, Place, Typing};
use handshake_text_mechanics::buffer::TextBuffer;
use handshake_text_mechanics::cursor::Cursor;
use std::time::{Duration, Instant};
use tree_sitter::Tree;

/// A text in which `|` is a caret and `‹` and `›` are the ends of a selection.
struct Editor {
    buffer: TextBuffer,
    selections: Selections,
    typing: Typing,
    language: &'static Language,
    tree: Option<Tree>,
}

impl Editor {
    fn new(language: &str, marked: &str) -> Self {
        let (mut text, mut cursors, mut start) = (String::new(), Vec::new(), 0);
        for character in marked.chars() {
            match character {
                '|' => cursors.push(Cursor::caret(text.len())),
                '‹' => start = text.len(),
                '›' => cursors.push(Cursor::selection(start, text.len())),
                _ => text.push(character),
            }
        }
        let buffer = TextBuffer::new(&text);
        let mut selections = Selections::default();
        selections.cursors.set_cursors(cursors, &buffer);
        Self {
            buffer,
            selections,
            typing: Typing::default(),
            language: Language::by_id(language).expect("a known language"),
            tree: None,
        }
    }

    fn with(&mut self, act: impl FnOnce(&mut Typing, &mut Place) -> Applied) -> &mut Self {
        let line_break = line_break(&self.buffer);
        let mut place = Place {
            buffer: &mut self.buffer,
            selections: &mut self.selections,
            language: self.language,
            indent: Indent {
                width: 4,
                spaces: true,
            },
            line_break,
            tree: self.tree.as_ref(),
        };
        let old = place.buffer.to_bytes();
        let applied = act(&mut self.typing, &mut place);
        if applied.places > 0 {
            self.tree = None;
        }
        // Outside the edits that it names, the text is the old one.
        let mut told: Vec<Option<u8>> = old.into_iter().map(Some).collect();
        for edit in applied.edits {
            let new = vec![None; edit.new_end - edit.start];
            told.splice(edit.start..edit.old_end, new);
        }
        let now = self.buffer.to_bytes();
        assert_eq!(told.len(), now.len());
        let same = |(told, now): (&Option<u8>, &u8)| told.is_none_or(|told| told == *now);
        assert!(told.iter().zip(&now).all(same));
        self
    }

    fn parse(&mut self) {
        let mut highlighter = Highlighter::for_language(self.language).expect("a grammar");
        highlighter.highlight(self.buffer.to_string().as_bytes());
        self.tree = highlighter.tree().cloned();
    }

    fn run(&mut self, command: Command) -> &mut Self {
        self.with(|typing, place| typing.run(command, place))
    }

    fn keys(&mut self, text: &str) -> &mut Self {
        for character in text.chars() {
            self.with(|typing, place| typing.type_text(character.encode_utf8(&mut [0; 4]), place));
        }
        self
    }

    /// The text with its cursors marked.
    fn seen(&self) -> String {
        let mut text = self.buffer.to_string();
        let mut marks = Vec::new();
        for cursor in self.selections.cursors.cursors() {
            if cursor.is_selection() {
                marks.extend([(cursor.min(), '‹'), (cursor.max(), '›')]);
            } else {
                marks.push((cursor.head, '|'));
            }
        }
        marks.sort();
        for (at, mark) in marks.into_iter().rev() {
            text.insert(at, mark);
        }
        text
    }
}

#[track_caller]
fn after(command: Command, language: &str, before: &str, expected: &str) {
    assert_eq!(
        Editor::new(language, before).run(command).seen(),
        expected,
        "{command:?}"
    );
}

#[test]
fn typed_pairs_and_new_lines() {
    let typed = |language, before, keys| Editor::new(language, before).keys(keys).seen();
    assert_eq!(typed("rust", "|", "f(a)"), "f(a)|");
    assert_eq!(typed("rust", "don|", "'t"), "don't|");
    assert_eq!(typed("rust", "‹ab›", "("), "(‹ab›)");
    assert_eq!(typed("rust", "|\n|", "{"), "{|}\n{|}");
    assert_eq!(typed("rust", "fn a() {|}", "\n"), "fn a() {\n    |\n}");
    assert_eq!(
        typed("rust", "fn a() {|}\r\n", "\n"),
        "fn a() {\r\n    |\r\n}\r\n"
    );
    assert_eq!(typed("python", "if a:|", "\n"), "if a:\n    |");
    assert_eq!(
        typed("python", "a = 1  # note:|", "\n"),
        "a = 1  # note:\n|"
    );
    assert_eq!(typed("rust", "    a(|b)", "\n"), "    a(\n        |b)");
    assert_eq!(typed("javascript", "/**|*/", "\n"), "/**\n * |\n */");
    assert_eq!(typed("rust", "fn a() {\n    |", "}"), "fn a() {\n}|");
    assert_eq!(typed("html", "<p>|</p>", "\n"), "<p>\n    |\n</p>");
    let mut editor = Editor::new("rust", "|");
    assert_eq!(editor.keys("(").run(Command::DeleteLeft).seen(), "|");
}

#[test]
fn lines_keep_their_text_and_breaks() {
    use Command::*;
    after(MoveLinesDown, "rust", "a|\r\nb", "b\r\na|");
    after(MoveLinesUp, "rust", "a\nb|", "b|\na");
    after(MoveLinesUp, "rust", "a\n|b\nc\n|d", "|b\na\n|d\nc");
    after(MoveLinesUp, "rust", "|a\nb", "|a\nb");
    after(CopyLinesDown, "rust", "a|", "a\na|");
    after(CopyLinesUp, "rust", "a|\r\n", "a|\r\na\r\n");
    after(DeleteLines, "rust", "a\nb|", "a|");
    after(DeleteLines, "rust", "‹a\n›b", "|b");
    after(JoinLines, "rust", "a  |\r\n   b\r\nc", "a| b\r\nc");
    after(SortAscending, "rust", "‹b\r\na›", "‹a\r\nb›");
    after(TrimLineEnds, "rust", "a  \r\nb\t|", "a\r\nb|");
    after(OutdentLines, "rust", "\t\ta|\n  b", "\ta|\n  b");
    after(IndentLines, "rust", "‹a\n\nb›", "‹    a\n\n    b›");
    after(Duplicate, "rust", "‹ab›c", "ab‹ab›c");
}

#[test]
fn comments_come_and_go() {
    use Command::*;
    for (language, code) in [
        ("python", "  a|\n"),
        ("html", "  a|\n"),
        ("bat", "a|"),
        ("rust", "é|\r\n"),
    ] {
        let mut editor = Editor::new(language, code);
        let commented = editor.run(ToggleLineComment).seen();
        assert_ne!(commented, code);
        assert_eq!(
            editor.run(ToggleLineComment).seen(),
            code,
            "{language}: {commented}"
        );
    }
    after(ToggleBlockComment, "rust", "‹a›", "/* ‹a› */");
    after(ToggleBlockComment, "rust", "/* ‹a› */", "‹a›");
    after(ToggleBlockComment, "rust", "|", "/* | */");
    after(
        ToggleLineComment,
        "rust",
        "‹    a\n  b›",
        "‹  //   a\n  // b›",
    );
}

#[test]
fn names_change_and_come_back() {
    use Command::*;
    after(SnakeCase, "rust", "parseHTTPBody|", "parse_http_body|");
    after(CamelCase, "rust", "‹_parse_http body›", "‹_parseHttp body›");
    after(KebabCase, "rust", "‹a == ParseBody›", "‹a == parse-body›");
}

#[test]
fn occurrences_columns_and_growing() {
    use Command::*;
    let mut editor = Editor::new("rust", "a|b ab abc ab");
    editor
        .run(SelectNextOccurrence)
        .run(SelectNextOccurrence)
        .run(SelectNextOccurrence);
    assert_eq!(editor.seen(), "‹ab› ‹ab› abc ‹ab›");
    after(
        SelectAllOccurrences,
        "rust",
        "‹ab› ab abc",
        "‹ab› ‹ab› ‹ab›c",
    );
    let mut editor = Editor::new("rust", "a|bc\n\nabc");
    editor.run(ColumnDown).run(ColumnDown).run(ColumnRight);
    assert_eq!(editor.seen(), "a‹b›c\n\na‹b›c");
    let mut editor = Editor::new("rust", "f(a, b|)");
    assert_eq!(editor.run(Expand).seen(), "f(a, ‹b›)");
    assert_eq!(editor.run(Expand).seen(), "f(‹a, b›)");
    assert_eq!(editor.run(Shrink).run(Shrink).seen(), "f(a, b|)");
}

/// A syntax tree knows more than the words around the caret: the call first, then the statement.
#[test]
fn growing_follows_the_syntax() {
    let mut editor = Editor::new("rust", "fn a() { b(c|, d); }");
    editor.parse();
    let mut steps = Vec::new();
    for _ in 0..4 {
        steps.push(editor.run(Command::Expand).seen());
    }
    assert_eq!(
        steps,
        [
            "fn a() { b(‹c›, d); }",
            "fn a() { b(‹c, d›); }",
            "fn a() { b‹(c, d)›; }",
            "fn a() { ‹b(c, d)›; }",
        ]
    );
}

#[test]
fn quotes_know_strings_and_comments_from_above() {
    let typed = |language, before, tree| {
        let mut editor = Editor::new(language, before);
        if tree {
            editor.parse();
        }
        editor.keys("'").seen()
    };
    for tree in [false, true] {
        assert_eq!(
            typed("python", "a = \"\"\"\nb |\n\"\"\"", tree),
            "a = \"\"\"\nb '|\n\"\"\""
        );
        assert_eq!(typed("javascript", "/*\n |\n*/", tree), "/*\n '|\n*/");
        assert_eq!(
            typed("javascript", "a = `\n`;\nb = |", tree),
            "a = `\n`;\nb = '|'"
        );
        assert_eq!(typed("javascript", "a = `${|} b`", tree), "a = `${'|'} b`");
        assert_eq!(
            typed("javascript", "a = `${{b}} |`;", tree),
            "a = `${{b}} '|`;"
        );
    }
}

#[test]
fn moved_and_pasted_lines_fit_their_place() {
    use Command::*;
    after(
        MoveLinesDown,
        "rust",
        "a|;\nif b {\n    c;\n}",
        "if b {\n    a|;\n    c;\n}",
    );
    after(
        MoveLinesUp,
        "rust",
        "if b {\n    c;\n}\na(\n    d|,\n);",
        "if b {\n    c;\n}\nd|,\na(\n);",
    );
    let pasted = |language, before, text: &str| {
        let mut editor = Editor::new(language, before);
        editor
            .with(|typing, place| typing.paste(text, place))
            .seen()
    };
    assert_eq!(
        pasted(
            "rust",
            "fn a() {\r\n    |\r\n}",
            "if b {\n            c;\n        }"
        ),
        "fn a() {\r\n    if b {\r\n        c;\r\n    }|\r\n}"
    );
    // The lines of a string are its text, and in Python only the person knows the indent.
    assert_eq!(
        pasted("javascript", "{\n    |\n}", "a = `\nb\n`;\nc;"),
        "{\n    a = `\nb\n`;\n    c;|\n}"
    );
    assert_eq!(
        pasted("python", "a = 1\n|", "    b = 2\n    c = 3"),
        "a = 1\n    b = 2\n    c = 3|"
    );
    assert_eq!(pasted("markdown", "  |", "a\n    b"), "  a\n    b|");
}

#[test]
fn tags_close_and_keep_one_name() {
    let typed = |language, before, keys| Editor::new(language, before).keys(keys).seen();
    assert_eq!(
        typed("html", "<p class=\"a\"|", ">"),
        "<p class=\"a\">|</p>"
    );
    assert_eq!(typed("html", "<br|", ">"), "<br>|");
    assert_eq!(typed("html", "<p|</p>", ">"), "<p>|</p>");
    assert_eq!(
        typed("html", "<ul><li>a</li><|", "/"),
        "<ul><li>a</li></ul>|"
    );
    assert_eq!(typed("typescriptreact", "a = b<c|", ">"), "a = b<c>|");
    assert_eq!(
        typed("typescriptreact", "a = <B c={() =|", "> 1}>"),
        "a = <B c={() => 1}>|</B>"
    );
    assert_eq!(
        typed("html", "<div|><div></div></div>", "x y"),
        "<divx y|><div></div></divx>"
    );
    let mut editor = Editor::new("xml", "<a><b>c</b|></a>");
    editor.run(Command::DeleteLeft);
    assert_eq!(editor.seen(), "<a><>c</|></a>");
    assert_eq!(editor.keys("de").seen(), "<a><de>c</de|></a>");
    after(Command::DeleteRight, "html", "<p|>a</p>", "<p|a</p>");
}

/// Every command on awkward texts: cursors stay on characters, and a command that says it changed nothing did not.
#[test]
fn no_command_breaks_a_text() {
    let texts = [
        "|",
        "é|\r\n|ü\r\n",
        "‹a\r\n›\r\n|b",
        "\t‹{é›}|\u{2028}x|",
        "|\n|\n|",
        "‹👩‍👩‍👧›👩‍👩‍👧|",
    ];
    for language in Language::all() {
        for text in texts {
            for &command in Command::ALL {
                let mut editor = Editor::new(language.id, text);
                let before = editor.buffer.to_string();
                let mut places = 0;
                editor.with(|typing, place| {
                    let applied = typing.run(command, place);
                    places = applied.places;
                    applied
                });
                let now = editor.buffer.to_string();
                assert_eq!(
                    places == 0,
                    before == now,
                    "{} {command:?} {text:?}",
                    language.id
                );
                for cursor in editor.selections.cursors.cursors() {
                    assert!(
                        now.is_char_boundary(cursor.anchor) && now.is_char_boundary(cursor.head)
                    );
                }
            }
        }
    }
}

#[test]
fn one_undo_takes_a_word_back() {
    let mut undo = UndoQueue::default();
    let mut text = String::new();
    for typed in "ab cd".chars() {
        let before = text.clone();
        text.push(typed);
        let kind = if typed == ' ' {
            EditKind::Space
        } else {
            EditKind::Typing
        };
        undo.record_kind(before, text.clone(), "typing", kind);
    }
    let last = undo.take_last("typing").expect("a step");
    assert_eq!((last.before.as_str(), last.after.as_str()), ("ab", "ab cd"));
}

/// The editor draws the coloured parts one behind the other, so a part drawn twice would show text twice.
#[test]
fn coloured_parts_never_overlap() {
    let samples = [
        ("markdown", "# A *b* `c`\n\n```rust\nfn a() {}\n```\n"),
        (
            "html",
            "<p class=\"a\">b</p><script>let a = 'b';</script><style>p { color: red }</style>",
        ),
        ("typescriptreact", "const a = <p>{b}</p>;"),
        ("python", "def a(b): return f\"{b}\""),
        ("yaml", "a: 'b' # c"),
        ("sql", "select a from b where c = 'd'"),
        ("powershell", "if ($a) { Write-Host \"$b\" }"),
        ("shell", "if [ \"$a\" ]; then echo b; fi"),
        ("json", "{\"a\": [1, true]}"),
        ("css", "a { color: #fff }"),
        ("c", "#include <a.h>\nint a = 1;"),
        ("cpp", "class A { public: int b; };"),
        ("toml", "[a]\nb = \"c\""),
        ("typescript", "let a: string = `b${c}`;"),
        ("javascript", "let a = /b/;"),
        ("rust", "fn a() -> u8 { 1 }"),
    ];
    for (id, text) in samples {
        let language = Language::by_id(id).expect("a known language");
        let mut highlighter =
            Highlighter::for_language(language).unwrap_or_else(|| panic!("{id} has no grammar"));
        let spans = highlighter.highlight(text.as_bytes());
        assert!(spans.len() > 1, "{id}: {spans:?}");
        assert!(
            spans
                .windows(2)
                .all(|pair| pair[0].byte_range.end <= pair[1].byte_range.start),
            "{id}: {spans:?}"
        );
    }
}

/// The same for the colours that come from the second thread: before they are there, after that, and when an edit
/// has moved them.
#[test]
fn late_colours_never_overlap() {
    let sound = |colours: &Highlighting, text: &str| {
        let spans = colours.spans();
        let apart = |pair: &[HighlightSpan]| pair[0].byte_range.end <= pair[1].byte_range.start;
        assert!(spans.windows(2).all(apart), "{text:?}: {spans:?}");
        assert!(
            spans
                .iter()
                .all(|span| text.get(span.byte_range.clone()).is_some()),
            "{text:?}: {spans:?}"
        );
        spans
    };
    let arrived = |colours: &Highlighting| {
        let asked = Instant::now();
        while colours.poll() == Poll::Pending {
            assert!(asked.elapsed() < Duration::from_secs(60), "no colours");
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    let text = "é = \"a👩b\" # ü\r\n\r\n/* ERROR: {{a}} @b $c */\n<p a='é'>👩</p>\n";
    let ids = [
        "scss",
        "less",
        "perl",
        "raku",
        "groovy",
        "dotenv",
        "ignore",
        "git-commit",
        "git-rebase",
        "log",
        "vb",
        "razor",
        "handlebars",
        "pug",
        "coffeescript",
        "latex",
        "bibtex",
        "shaderlab",
        "rust",
        "html",
        "markdown",
        "typescript",
    ];
    for id in ids {
        let language = Language::by_id(id).expect("a known language");
        let colours = Highlighting::for_language(text, language, usize::MAX);
        sound(&colours, text);
        arrived(&colours);
        sound(&colours, text);
        let edits = [
            text.replacen("a👩b", "👩é", 1),
            text.replacen("\r\n\r\n/*", "", 1),
            format!("/*{text}"),
            text.to_owned(),
        ];
        for (edit, revision) in edits.iter().zip(2..) {
            colours.ensure(revision, || edit.clone().into_bytes());
            sound(&colours, edit);
            arrived(&colours);
            // What was kept from before must give what a new document gets.
            let fresh = Highlighting::for_language(edit, language, usize::MAX);
            arrived(&fresh);
            assert_eq!(sound(&colours, edit), fresh.spans(), "{id}: {edit:?}");
        }
    }
}

/// Of a long text only the part around the caret is read. That must not change what a key does.
#[test]
fn a_long_text_is_typed_in_like_a_short_one() {
    let long = "<div class=\"a\">\n  <p>it's</p>\n</div>\n\n".repeat(20_000);
    let typed = |above: &str, text: &str, marked: &str| {
        let mut editor = Editor::new("html", &format!("{above}{marked}{above}"));
        editor.keys(text);
        let shown = editor.seen();
        let shown = shown
            .strip_prefix(above)
            .and_then(|shown| shown.strip_suffix(above));
        shown.expect("the rest stays").to_owned()
    };
    for (text, marked, expected) in [
        ("b", "<u|>a</u>", "<ub|>a</ub>"),
        (">", "<u|", "<u>|</u>"),
        ("/", "<u>a<|", "<u>a</u>|"),
        ("\"", "<a b=|>", "<a b=\"|\">"),
        ("\n", "<u>|</u>", "<u>\n    |\n</u>"),
    ] {
        assert_eq!(typed("", text, marked), expected);
        assert_eq!(typed(&long, text, marked), expected, "in a long text");
    }
}
