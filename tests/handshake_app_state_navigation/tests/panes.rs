use std::sync::Arc;

use handshake_app_state_navigation::{
    modules::ModuleId,
    pane::{PaneId, PaneType},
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
