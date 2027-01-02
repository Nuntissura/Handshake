use handshake_app_state_shared_find::{Effect, Seen, SharedFind, Surface};

fn seen<'a>(active: Surface, code: Option<&'a str>, note: Option<&'a str>) -> Seen<'a> {
    Seen { active, code, note, files: None }
}

#[test]
fn the_other_editor_looks_for_the_same_text() {
    let mut find = SharedFind::default();
    assert_eq!(find.update(seen(Surface::Code, Some("fox"), None)), Some(Effect::Note("fox".into())));
    assert_eq!(find.update(seen(Surface::Code, Some("fox"), Some("fox"))), None);
    let changed = find.update(seen(Surface::Note, Some("fox"), Some("foxes")));
    assert_eq!(changed, Some(Effect::Code("foxes".into())));
}

#[test]
fn closing_one_closes_both_and_it_stays_closed() {
    let mut find = SharedFind::default();
    find.update(seen(Surface::Code, Some("fox"), None));
    assert_eq!(find.update(seen(Surface::Code, None, Some("fox"))), Some(Effect::CloseBoth));
    assert_eq!(find.update(seen(Surface::Code, None, None)), None);
}

#[test]
fn the_workspace_search_only_leads_after_its_command() {
    let files = Seen { files: Some("fox"), ..seen(Surface::Files, None, None) };
    let mut find = SharedFind::default();
    assert_eq!(find.update(files), None);
    find.open();
    assert_eq!(find.update(files), Some(Effect::Note("fox".into())));
}
