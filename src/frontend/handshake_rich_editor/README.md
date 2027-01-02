# Rich editor state

The state and logic of the note editor, without a screen toolkit. `session` holds one open note and every
change that can be made to it; the other crates are its parts. A host draws the note, reads keyboard and
pointer, and answers where text stands on the page (`session::PaintedPage`, `layout_requests`).

Where each feature lives and what has shown that it works. A live run counts only for the commit it names.

```json
[
  {"feature": "blocks", "files": ["session/src/commands.rs", "session/src/insert.rs", "selection/src/lib.rs", "block_identity/src/lib.rs"], "test": "none yet: to be seen in the running app"},
  {"feature": "inline marks", "files": ["session/src/input.rs", "session/src/commands.rs"], "test": "none yet: to be seen in the running app"},
  {"feature": "tables", "files": ["session/src/commands.rs", "slash_commands/src/executor.rs"], "test": "live run 1 on 075cc0faf, step: slash menu and table"},
  {"feature": "lists", "files": ["session/src/input.rs"], "test": "none yet: to be seen in the running app"},
  {"feature": "wikilinks", "files": ["links/src/autocomplete.rs", "links/src/confirm.rs", "links/src/resolver.rs", "session/src/menus.rs"], "test": "live run 1 on 075cc0faf, step: [[ link"},
  {"feature": "inline tags", "files": ["links/src/tags.rs", "links/src/tag_menu.rs", "session/src/menus.rs"], "test": "live run 1 on 075cc0faf, step: # tag"},
  {"feature": "transclusion", "files": ["links/src/transclusion_resolver.rs", "session/src/commands.rs"], "test": "none yet: to be seen in the running app"},
  {"feature": "embeds", "files": ["embed_model/src/lib.rs", "embed_loading/src/lib.rs", "embed_model/src/note_embed.rs", "session/src/insert.rs", "session/src/commands.rs"], "test": "none yet: to be seen in the running app"},
  {"feature": "slash commands", "files": ["slash_commands/src/registry.rs", "slash_commands/src/executor.rs", "session/src/menus.rs", "session/src/commands.rs"], "test": "live run 1 on 075cc0faf, step: slash menu and table"},
  {"feature": "writing assistant", "files": ["session/src/completion.rs"], "test": "none yet: to be seen in the running app"},
  {"feature": "properties", "files": ["properties/src/lib.rs", "properties/src/metadata_client.rs"], "test": "none yet: to be seen in the running app"},
  {"feature": "find and replace", "files": ["find_replace/src/lib.rs", "find_replace/src/scanner.rs", "session/src/find.rs"], "test": "live run 1 on 075cc0faf, step: find and replace"},
  {"feature": "daily notes", "files": ["daily_notes/src/lib.rs", "daily_notes/src/journal_store.rs", "daily_notes/src/journal_text.rs"], "test": "live run 1 on 075cc0faf, step: daily note"},
  {"feature": "reading mode", "files": ["outline/src/reading_mode.rs"], "test": "live run 1 on 075cc0faf, step: outline and reading mode"},
  {"feature": "outline", "files": ["outline/src/lib.rs"], "test": "live run 1 on 075cc0faf, step: outline and reading mode"},
  {"feature": "markdown projection", "files": ["export/src/lib.rs"], "test": "none yet: to be seen in the running app"},
  {"feature": "export", "files": ["export/src/lib.rs"], "test": "none yet: to be seen in the running app (live run 1 did not write a file)"},
  {"feature": "input method", "files": ["composition/src/lib.rs", "session/src/input.rs"], "test": "tests/handshake_rich_editor/tests/unsaved_text.rs: composed_text_enters_the_note_once_and_only_when_committed"},
  {"feature": "caret and selection", "files": ["selection/src/lib.rs", "layout_requests/src/text_box.rs", "session/src/caret.rs"], "test": "none yet: to be seen in the running app"},
  {"feature": "undo", "files": ["session/src/undo.rs"], "test": "none yet: to be seen in the running app"},
  {"feature": "drafts", "files": ["drafts/src/draft_manager.rs", "session/src/saving.rs"], "test": "tests/handshake_rich_editor/tests/unsaved_text.rs: last_words_are_stored_on_close_offered_again_and_kept_until_saved"},
  {"feature": "save", "files": ["saving/src/save_manager.rs", "session/src/saving.rs"], "test": "tests/handshake_rich_editor/tests/unsaved_text.rs: text_typed_during_a_save_stays_unsaved_and_the_next_save_takes_the_newest"},
  {"feature": "conflict", "files": ["saving/src/save_manager.rs", "session/src/saving.rs"], "test": "tests/handshake_rich_editor/tests/unsaved_text.rs: a_clash_shows_both_versions_and_overwrites_only_after_a_second_yes"},
  {"feature": "save recovery", "files": ["saving/src/save_manager.rs", "document_state/src/owner.rs"], "test": "tests/handshake_rich_editor/tests/unsaved_text.rs: a_lost_answer_keeps_the_text_and_sends_nothing_by_itself"},
  {"feature": "first save of a new note", "files": ["saving/src/first_save.rs", "session/src/saving.rs"], "test": "tests/handshake_rich_editor/tests/unsaved_text.rs: a_new_note_is_known_to_hold_text_and_keeps_what_is_typed_during_its_first_save"}
]
```
