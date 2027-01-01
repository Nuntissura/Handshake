//! What a server or a formatter does to a text must not lose anything of it.
use handshake_code_editor_builtin_languages::{format, Builtin, FormatError, FormatOptions};
use handshake_code_editor_language_server::{change_between, Change};

/// The text after a change, as a server reads it.
fn apply(text: &str, change: &Change) -> String {
    let byte = |place: (u32, u32)| {
        let start = text.split_inclusive('\n').take(place.0 as usize).map(str::len).sum::<usize>();
        let mut units = 0;
        let rest = text[start..].char_indices();
        let found = rest.into_iter().find(|(_, letter)| {
            let here = units >= place.1;
            units += letter.len_utf16() as u32;
            here
        });
        found.map_or(text.len(), |(at, _)| start + at)
    };
    let (start, end) = (change.range.start, change.range.end);
    let (start, end) = (byte((start.line, start.character)), byte((end.line, end.character)));
    format!("{}{}{}", &text[..start], change.text, &text[end..])
}


#[test]
fn a_change_makes_the_new_text_out_of_the_old() {
    let texts = [
        "", "a", "aa", "aaa", "a\n", "a\r\n", "a\r\nb", "a\nb", "\r\n\r\n", "\n\n", "é", "è", "😀", "😁", "a😀b\r\n",
        "a😁b\r\nc", "one\r\ntwo\r\nthree", "one\r\ntwo three", "one\n two\nthree\n",
    ];
    for old in texts {
        for new in texts {
            let made = change_between(old, new).map_or(old.to_owned(), |change| apply(old, &change));
            assert_eq!(made, new, "from {old:?}");
        }
    }
}

#[test]
fn formatting_changes_only_the_layout() {
    let options = FormatOptions::default();
    let cases = [
        (Builtin::JsonWithComments, "{ // why\n\"a\":1.0,\"b\" : [1,2,  3], }"),
        (Builtin::Yaml, "a:   1\nb:   \"1\" # why\nc:\n    - x\n    -   y: |\n          text  here\n"),
        (Builtin::Toml, "a=1\n# why\n[ b ]\nc=[1,2,\n3]\nd='''\n  x  '''\n"),
        (Builtin::Html, "<div><p>one  <b>two</b>three</p><pre>  a\n   b</pre><script>let a = `\n  x`;</script></div>"),
        (Builtin::Xml, "<?xml version=\"1.0\"?><a>\n\n\n<b c=\"1\"  d='2'> text  <i> x</i> &amp; here </b>\n\n<!-- why --><e/><f> </f><g><h/></g></a>"),
        (Builtin::Css, "a{color:RED;background:url('x  y.png')}/* why */ b>c::after{content:'  x'}"),
        (Builtin::Scss, "$a:1px;.b{&:hover{width:$a}} // why\n"),
    ];
    for (builtin, text) in cases {
        for text in [text.to_owned(), text.replace('\n', "\r\n")] {
            let formatted = format(builtin, &text, &options).unwrap_or_else(|error| panic!("{builtin:?}: {error}"));
            assert_ne!(formatted, text, "{builtin:?}");
            assert_eq!(formatted.contains("\r\n"), text.contains("\r\n"), "{builtin:?}");
            assert_eq!(format(builtin, &formatted, &options).as_ref(), Ok(&formatted), "{builtin:?} again");
        }
    }
    assert!(matches!(format(Builtin::Json, "{\"a\":", &options), Err(FormatError::Syntax(_))));
}

#[test]
fn a_formatted_note_keeps_its_links_and_marks() {
    let kept = [
        "[[Other note#Part|shown]]", "![[image.png|300]]", "> [!tip]- Title", "==marked==", "%%hidden%%", "^block-1",
        "#tag/sub", "$a_b * c$", "[^1]", "- [ ] open", "- [x] done", "key: [a,   b]", "| a_b | c |",
    ];
    let note = "---\nkey: [a,   b]\n---\n\n# Title\nText  [[Other note#Part|shown]] and ==marked== %%hidden%% #tag/sub\n\n\n\n\
        ![[image.png|300]]\n\n> [!tip]- Title\n> text\n\n*  [ ] open\n*  [x] done\n\nFormula $a_b * c$ and[^1] ^block-1\n\n\
        |a_b|c|\n|-|-|\n|1|2|\n\n[^1]: a note\n\n```rust\nfn  a(){}\n```\n";
    let formatted = format(Builtin::Markdown, note, &FormatOptions::default()).unwrap();
    assert_ne!(formatted, note);
    for part in kept.iter().chain(&["fn  a(){}"]) {
        assert!(formatted.contains(part), "{part} is gone from:\n{formatted}");
    }
}
