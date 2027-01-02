//! Replacing puts in what was asked for, and only where it was asked for.

use handshake_code_editor_view_model::find::FindState;
use handshake_text_mechanics::buffer::TextBuffer;

struct Find {
    state: FindState,
    buffer: TextBuffer,
    revision: u64,
}

impl Find {
    fn new(text: &str, pattern: &str, regex: bool, replacement: &str) -> Self {
        let mut state = FindState::default();
        state.set_pattern(pattern.to_owned());
        state.set_toggles(false, false, regex);
        state.set_replacement(replacement.to_owned());
        let buffer = TextBuffer::new(text);
        Self {
            state,
            buffer,
            revision: 1,
        }
    }

    /// As a host does it: one change of the document, then one undo step and a new search.
    fn replace_all(&mut self) -> String {
        self.state.search(&self.buffer, self.revision);
        let count = self.state.matches.len();
        let applied = self.state.replace_all(&mut self.buffer, self.revision);
        assert_eq!(applied, count);
        self.revision += 1;
        self.state.search(&self.buffer, self.revision);
        self.buffer.to_string()
    }
}

#[test]
fn groups_lines_and_capitals() {
    let replaced = |text, pattern, by| Find::new(text, pattern, true, by).replace_all();
    assert_eq!(
        replaced("ab=cd\nx=y", r"(\w+)=(\w+)", "$2=$1$$"),
        "cd=ab$\ny=x$"
    );
    assert_eq!(
        replaced("one two", r"(\w)(\w*)", r"\u$1$2\n"),
        "One\n Two\n"
    );
    assert_eq!(replaced("ab", "(a)(b)", r"\U$1\l$2$3"), "Ab$3");
    assert_eq!(replaced("a\r\nb\r\n", "^", "> "), "> a\r\n> b\r\n> ");
    assert_eq!(replaced("a\r\nb\r\nc", r"a\nb$", r"x\ny"), "x\r\ny\r\nc");

    let mut find = Find::new("foo Foo FOO foo-Bar", "foo", false, "item");
    find.state.set_preserve_case(true);
    assert_eq!(find.replace_all(), "item Item ITEM item-Bar");
    let mut lines = Find::new("a\r\nb\r\na", "a\nb", false, "c\nd");
    assert_eq!(lines.replace_all(), "c\r\nd\r\na");
}

#[test]
fn a_selection_keeps_the_rest_out() {
    let mut find = Find::new("a a a a a", "a", false, "bbb");
    find.state.set_scope(Some(vec![2..3, 6..9]));
    assert_eq!(find.replace_all(), "a bbb a bbb bbb");
    assert_eq!(find.state.scope(), Some([2..5, 8..15].as_slice()));
    // Typing before and inside a range moves it along.
    find.buffer.insert(0, "xx").expect("a place");
    find.revision += 1;
    find.state.search(&find.buffer, find.revision);
    assert_eq!(find.state.scope(), Some([4..7, 10..17].as_slice()));
    find.buffer.insert(5, "a").expect("a place");
    find.revision += 1;
    find.state.search(&find.buffer, find.revision);
    assert_eq!(find.state.scope(), Some([4..8, 11..18].as_slice()));
}

#[test]
fn many_matches_are_one_change() {
    let text = "a1\r\n".repeat(25_000);
    let mut find = Find::new(&text, r"(a)(\d)", true, r"\U$1$2\n$1");
    let all = find.replace_all();
    assert!(all == "A1\r\na\r\n".repeat(25_000), "a wrong text");
    // The matches are those of another text now.
    find.revision += 1;
    assert_eq!(find.state.replace_all(&mut find.buffer, find.revision), 0);
}

#[test]
fn one_match_after_the_other() {
    let mut find = Find::new("ab ab ab", "(a)(b)", true, "$1$1$2");
    for expected in ["aab ab ab", "aab aab ab", "aab aab aab"] {
        find.state.search(&find.buffer, find.revision);
        assert!(find.state.replace_current(&mut find.buffer, find.revision));
        find.revision += 1;
        assert_eq!(find.buffer.to_string(), expected);
    }
}
