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

    fn replace_all(&mut self) -> String {
        self.state.search(&self.buffer, self.revision);
        let batch = self
            .state
            .next_replace_batch(self.revision)
            .expect("a match");
        let applied = batch.apply(&mut self.buffer);
        self.revision += 1;
        self.state.search(&self.buffer, self.revision);
        self.state
            .finish_replace_batch(&batch, applied, self.revision);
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
