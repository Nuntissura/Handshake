use handshake_git::{Conflict, TextState, Version};
use handshake_source_control::{Choice, Merge, RegionKind};

fn merge(base: &str, current: &str, incoming: &str) -> Merge {
    let version = |text: &str| Version { state: TextState::Text, text: text.to_owned() };
    let conflict = Conflict {
        path: "file.txt".into(),
        base: version(base),
        current: version(current),
        incoming: version(incoming),
        current_name: "main".into(),
        incoming_name: "work".into(),
        in_folder: version(""),
        seen: String::new(),
    };
    Merge::new(conflict).unwrap()
}

fn choose_all(merge: &mut Merge, choice: Choice) -> String {
    for at in 0..merge.regions.len() {
        if merge.regions[at].kind == RegionKind::Conflict {
            merge.choose(at, choice.clone());
        }
    }
    merge.result().unwrap()
}

#[test]
fn a_side_is_taken_with_all_its_lines() {
    // The incoming change covers more lines than the current one.
    let (base, current, incoming) = ("1\n2\n3\n4\n5\n", "1\ntwo\n3\n4\n5\nlast", "1\nII\nIII\nIV\n5\n");
    let mut merge = merge(base, current, incoming);
    assert_eq!(merge.result(), Err(1));
    assert_eq!(choose_all(&mut merge, Choice::Current), "1\ntwo\n3\n4\n5\nlast");
    assert_eq!(choose_all(&mut merge, Choice::Incoming), "1\nII\nIII\nIV\n5\nlast");
}

#[test]
fn line_ends_stay() {
    let mut both = merge("a\r\nb\r\n", "a\r\nours", "a\r\ntheirs\r\n");
    assert_eq!(choose_all(&mut both, Choice::CurrentThenIncoming), "a\r\nours\r\ntheirs\r\n");
    assert_eq!(merge("a\nb\nc\n", "A\nb\nc\n", "a\nb\nC\n").result().unwrap(), "A\nb\nC\n");
}
