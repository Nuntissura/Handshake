use std::sync::Arc;

use handshake_app_state_navigation::{
    modules::ModuleId,
    pane::{PaneId, PaneType},
    restore::Restore,
    tabs::{TabBarState, TabState},
    Panes, Place,
};

fn tab(kind: PaneType, content: &str) -> TabState {
    TabState { content_id: Some(content.to_owned()), ..TabState::new(kind) }
}

fn panes() -> (Panes, PaneId, PaneId) {
    let (a, b): (PaneId, PaneId) = (Arc::from("pane-a"), Arc::from("pane-b"));
    let bar = |id: &PaneId, tabs| (id.clone(), TabBarState::new(id.clone(), tabs));
    let code = vec![tab(PaneType::CodeSymbol, "one"), tab(PaneType::CodeSymbol, "two")];
    let mut panes = Panes::new([bar(&a, code), bar(&b, vec![tab(PaneType::LoomWikiPage, "note")])].into());
    panes.active = Some(a.clone());
    (panes, a, b)
}

#[test]
fn a_note_goes_to_the_notes_and_an_open_page_is_not_opened_twice() {
    let (mut panes, a, b) = panes();
    assert_eq!(panes.open(Place::Shown, tab(PaneType::LoomWikiPage, "other")), Some(b.clone()));
    assert_eq!(panes.open(Place::Shown, tab(PaneType::CodeSymbol, "one")), Some(a.clone()));
    assert_eq!((panes.bars[&a].tabs.len(), panes.bars[&a].active_index), (2, 0));
    assert_eq!(panes.open(Place::Pane(Arc::from("gone")), tab(PaneType::Jobs, "x")), None);
    assert_eq!(panes.active, Some(a));
}

#[test]
fn tabs_that_wait_to_be_closed_are_found_where_they_are_now() {
    let (mut panes, a, b) = panes();
    panes.close_later([(a.clone(), 0), (a.clone(), 1), (b.clone(), 0)]);
    assert_eq!(panes.next_close(), Some((a.clone(), 0)));
    // While the person was asked about the first, the second went to the other pane and the third was closed.
    let moved = panes.bars.get_mut(&a).unwrap().take_tab(1).unwrap();
    let other = panes.bars.get_mut(&b).unwrap();
    other.close_tab(0);
    other.insert_tab(moved);
    assert_eq!(panes.next_close(), Some((b, 0)));
    assert_eq!(panes.next_close(), None);
}

#[test]
fn another_module_keeps_what_is_open() {
    let (mut panes, a, _) = panes();
    panes.show_module(ModuleId::Lab);
    let bar = &panes.bars[&a];
    assert_eq!(bar.active().unwrap().pane_type, PaneType::ModelRuntime);
    assert!(["one", "two"].iter().all(|id| bar.tabs.iter().any(|tab| tab.content_id.as_deref() == Some(id))));
}

#[test]
fn a_file_that_cannot_be_read_now_stays_in_the_stored_layout() {
    let (mut panes, a, b) = panes();
    panes.bars.get_mut(&a).unwrap().activate(1);
    let wanted = panes.wanted(|file| file == "two", |_| false, |_| false);
    assert_eq!((wanted.files.into_iter().collect::<Vec<_>>(), wanted.notes), (vec!["one".to_owned()], vec!["note".to_owned()]));

    let mut restore = Restore::default();
    restore.file_not_read(&panes, "one");
    panes.bars.get_mut(&a).unwrap().close_tab(0);
    let stored = |restore: &Restore| {
        let mut bars = panes.bars.clone().into_iter().collect();
        restore.keep_unread_files(&mut bars);
        let bar = &bars[&a];
        (bar.tabs.len(), bar.active().unwrap().content_id.clone())
    };
    assert_eq!(stored(&restore), (2, Some("two".to_owned())));
    restore.forget_open_files(|file| file == "one");
    assert_eq!(stored(&restore), (1, Some("two".to_owned())));
    assert!(panes.bars.contains_key(&b));
}

#[test]
fn a_save_without_an_editor_in_front_goes_to_the_only_unsaved_note_in_sight() {
    let (mut panes, a, b) = panes();
    assert_eq!(panes.with_only_unsaved_note(|note| note == "note", |_| false), Some(b.clone()));
    assert_eq!(panes.with_only_unsaved_note(|note| note == "note", |_| true), None);
    panes.open(Place::Pane(a), tab(PaneType::LoomWikiPage, "other"));
    assert_eq!(panes.with_only_unsaved_note(|_| true, |_| false), None);
}

#[test]
fn stepping_through_the_panes_goes_round() {
    let (mut panes, a, b) = panes();
    assert!(panes.step(true));
    assert_eq!(panes.active, Some(b.clone()));
    panes.step(true);
    assert_eq!(panes.active, Some(a.clone()));
    panes.step(false);
    assert_eq!(panes.active, Some(b.clone()));
    panes.active = None;
    panes.step(false);
    assert_eq!(panes.active, Some(b));
    assert!(!Panes::default().step(true));
}

#[test]
fn a_utility_page_does_not_hide_that_the_editor_changed() {
    use handshake_app_state_navigation::target::EditorsSeen;
    let (mut panes, a, _) = panes();
    let mut seen = EditorsSeen::default();
    let mut show = |panes: &mut Panes, kind: PaneType, id: Option<&str>| {
        let mut tab = TabState::new(kind);
        tab.content_id = id.map(str::to_owned);
        panes.bars.insert(a.clone(), TabBarState::new(a.clone(), vec![tab]));
        seen.changed("ws", panes, |id| id.starts_with("new-")).len()
    };
    show(&mut panes, PaneType::LoomWikiPage, Some("KRD-1"));
    assert_eq!(show(&mut panes, PaneType::Problems, None), 0);
    assert_eq!(show(&mut panes, PaneType::LoomWikiPage, Some("new-1")), 0);
    assert_eq!(show(&mut panes, PaneType::LoomWikiPage, Some("KRD-1")), 0);
    assert_eq!(show(&mut panes, PaneType::LoomWikiPage, Some("KRD-2")), 1);
}
