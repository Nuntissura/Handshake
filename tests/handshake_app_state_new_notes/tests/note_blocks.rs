use handshake_app_state_document_lifecycle::code_saving::Mark;
use handshake_app_state_document_lifecycle::note_blocks::{NoteBlock, NoteBlocks, Reopened};

fn block(note: u64, code: &str) -> NoteBlock {
    NoteBlock { document_id: "KRD-1".into(), path: vec![0], expected_note: note.into(), expected_text: code.into() }
}

#[test]
fn edits_are_never_replaced_by_a_note_that_changed() {
    let mut blocks = NoteBlocks::default();
    assert_eq!(blocks.open("b", block(1, "a"), None), Reopened::AsItWas);
    assert_eq!(blocks.open("b", block(1, "a"), Some(true)), Reopened::AsItWas);
    assert_eq!(blocks.open("b", block(2, "a"), Some(true)), Reopened::BothChanged);
    assert_eq!(blocks.to_save("b").unwrap().expected_note, 1, "the save is still refused by the note");
    assert_eq!(blocks.open("b", block(2, "a"), Some(false)), Reopened::ShowAnew);
    assert_eq!(blocks.to_save("b").unwrap().expected_note, 2);
}

#[test]
fn a_block_is_stored_once_at_a_time_and_a_closed_one_no_more() {
    let (mut blocks, mark) = (NoteBlocks::default(), Mark { version: 3, opening: 1 });
    blocks.open("b", block(1, "a"), None);
    blocks.put("b", block(2, "new"), 7, mark);
    assert!(blocks.to_save("b").is_err());
    assert_eq!(blocks.open("b", block(3, "x"), Some(false)), Reopened::BothChanged);
    assert_eq!(blocks.waiting()[0].note_version, 7);
    assert_eq!(blocks.ended("b"), Some(mark));
    assert!(blocks.to_save("b").is_ok() && blocks.is_idle());
    blocks.put("b", block(4, "new"), 8, mark);
    blocks.close("b");
    assert!(blocks.waiting().is_empty() && blocks.ended("b").is_none());
}
