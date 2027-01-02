use crate::start_keys::TEXT;

/// Something a key or menu can order.
#[derive(Debug, PartialEq, Eq)]
pub struct Command {
    /// The lasting name in the app, for the host and for models.
    pub name: &'static str,
    /// The name in VS Code, where it has this command; a `keybindings.json` may use either.
    pub vscode: &'static str,
    /// What a person reads.
    pub title: &'static str,
}

impl Command {
    /// It works on the text that the cursor is in: never on a text in another part of the window.
    pub fn is_for_cursor(&self) -> bool {
        TEXT.1.iter().any(|(_, name, _)| *name == self.name)
    }
}

/// The command with this name of the app or of VS Code. The settings wrote "code.", "rich." and "app." before a name.
pub(crate) fn find(name: &str) -> Option<&'static Command> {
    let name = match name {
        "app.quick_switcher.open" => "quick_open",
        "app.command_palette.open" => "open_command_palette",
        "merge_backward" => "delete_left",
        "workbench.view.search" => "show_search",
        name => name.strip_prefix("code.").or_else(|| name.strip_prefix("rich.")).unwrap_or(name),
    };
    (!name.is_empty()).then(|| COMMANDS.iter().find(|command| command.name == name || command.vscode == name))?
}

macro_rules! commands {
    ($($name:literal, $vscode:literal, $title:literal;)*) => {
        /// Every command of the app that a key can have.
        pub const COMMANDS: &[Command] = &[$(Command { name: $name, vscode: $vscode, title: $title }),*];
    };
}

commands! {
    // Cursor and selection
    "move_cursor_left", "cursorLeft", "Move Cursor Left";
    "move_cursor_right", "cursorRight", "Move Cursor Right";
    "move_cursor_up", "cursorUp", "Move Cursor Up";
    "move_cursor_down", "cursorDown", "Move Cursor Down";
    "move_cursor_word_left", "cursorWordLeft", "Move Cursor Word Left";
    "move_cursor_word_right", "cursorWordEndRight", "Move Cursor Word Right";
    "move_cursor_line_start", "cursorHome", "Move to Line Start";
    "move_cursor_line_end", "cursorEnd", "Move to Line End";
    "move_cursor_doc_start", "cursorTop", "Move to Beginning";
    "move_cursor_doc_end", "cursorBottom", "Move to End";
    "move_cursor_page_up", "cursorPageUp", "Move Page Up";
    "move_cursor_page_down", "cursorPageDown", "Move Page Down";
    "select_left", "cursorLeftSelect", "Select Left";
    "select_right", "cursorRightSelect", "Select Right";
    "select_up", "cursorUpSelect", "Select Up";
    "select_down", "cursorDownSelect", "Select Down";
    "select_word_left", "cursorWordLeftSelect", "Select Word Left";
    "select_word_right", "cursorWordEndRightSelect", "Select Word Right";
    "select_line_start", "cursorHomeSelect", "Select to Line Start";
    "select_line_end", "cursorEndSelect", "Select to Line End";
    "select_doc_start", "cursorTopSelect", "Select to Beginning";
    "select_doc_end", "cursorBottomSelect", "Select to End";
    "select_page_up", "cursorPageUpSelect", "Select Page Up";
    "select_page_down", "cursorPageDownSelect", "Select Page Down";
    "select_all", "editor.action.selectAll", "Select All";
    "select_lines", "expandLineSelection", "Expand Line Selection";
    "expand_selection", "editor.action.smartSelect.expand", "Expand Selection";
    "shrink_selection", "editor.action.smartSelect.shrink", "Shrink Selection";
    "scroll_line_up", "scrollLineUp", "Scroll Line Up";
    "scroll_line_down", "scrollLineDown", "Scroll Line Down";
    "scroll_page_up", "scrollPageUp", "Scroll Page Up";
    "scroll_page_down", "scrollPageDown", "Scroll Page Down";
    "jump_to_bracket", "editor.action.jumpToBracket", "Go to Bracket";
    "select_to_bracket", "editor.action.selectToBracket", "Select to Bracket";
    "add_cursor_above", "editor.action.insertCursorAbove", "Add Cursor Above";
    "add_cursor_below", "editor.action.insertCursorBelow", "Add Cursor Below";
    "carets_at_line_ends", "editor.action.insertCursorAtEndOfEachLineSelected", "Add Cursors to Line Ends";
    "select_next_occurrence", "editor.action.addSelectionToNextFindMatch", "Add Selection to Next Find Match";
    "skip_occurrence", "editor.action.moveSelectionToNextFindMatch", "Move Last Selection to Next Find Match";
    "select_all_occurrences", "editor.action.selectHighlights", "Select All Occurrences";
    "change_all_occurrences", "editor.action.changeAll", "Change All Occurrences";
    "undo_cursors", "cursorUndo", "Cursor Undo";
    "redo_cursors", "cursorRedo", "Cursor Redo";
    "cancel_multi_cursor", "removeSecondaryCursors", "Remove Secondary Cursors";
    "column_select_left", "cursorColumnSelectLeft", "Column Select Left";
    "column_select_right", "cursorColumnSelectRight", "Column Select Right";
    "column_select_up", "cursorColumnSelectUp", "Column Select Up";
    "column_select_down", "cursorColumnSelectDown", "Column Select Down";
    "toggle_column_selection", "editor.action.toggleColumnSelection", "Column Selection Mode";

    // Changing text
    "undo", "undo", "Undo";
    "redo", "redo", "Redo";
    "undo_across_panes", "", "Undo Cross-Pane";
    "cut", "editor.action.clipboardCutAction", "Cut";
    "copy", "editor.action.clipboardCopyAction", "Copy";
    "paste", "editor.action.clipboardPasteAction", "Paste";
    "paste_plain", "", "Paste Without Formatting";
    "delete_left", "deleteLeft", "Delete Left";
    "delete_right", "deleteRight", "Delete Right";
    "delete_word_left", "deleteWordLeft", "Delete Word Left";
    "delete_word_right", "deleteWordRight", "Delete Word Right";
    "delete_line", "editor.action.deleteLines", "Delete Line";
    "insert_newline", "lineBreakInsert", "Insert Line Break";
    "insert_line_below", "editor.action.insertLineAfter", "Insert Line Below";
    "insert_line_above", "editor.action.insertLineBefore", "Insert Line Above";
    "insert_tab", "tab", "Insert Tab";
    "indent_line", "editor.action.indentLines", "Indent Line";
    "dedent_line", "editor.action.outdentLines", "Outdent Line";
    "toggle_comment", "editor.action.commentLine", "Toggle Line Comment";
    "add_line_comment", "editor.action.addCommentLine", "Add Line Comment";
    "remove_line_comment", "editor.action.removeCommentLine", "Remove Line Comment";
    "toggle_block_comment", "editor.action.blockComment", "Toggle Block Comment";
    "move_line_up", "editor.action.moveLinesUpAction", "Move Line Up";
    "move_line_down", "editor.action.moveLinesDownAction", "Move Line Down";
    "copy_line_up", "editor.action.copyLinesUpAction", "Copy Line Up";
    "copy_line_down", "editor.action.copyLinesDownAction", "Copy Line Down";
    "duplicate_line", "editor.action.duplicateSelection", "Duplicate Selection";
    "join_lines", "editor.action.joinLines", "Join Lines";
    "sort_lines_ascending", "editor.action.sortLinesAscending", "Sort Lines Ascending";
    "sort_lines_descending", "editor.action.sortLinesDescending", "Sort Lines Descending";
    "trim_trailing_whitespace", "editor.action.trimTrailingWhitespace", "Trim Trailing Whitespace";
    "transform_to_uppercase", "editor.action.transformToUppercase", "Transform to Uppercase";
    "transform_to_lowercase", "editor.action.transformToLowercase", "Transform to Lowercase";
    "transform_to_titlecase", "editor.action.transformToTitlecase", "Transform to Title Case";
    "transform_to_snakecase", "editor.action.transformToSnakecase", "Transform to Snake Case";
    "transform_to_camelcase", "editor.action.transformToCamelcase", "Transform to Camel Case";
    "transform_to_pascalcase", "editor.action.transformToPascalcase", "Transform to Pascal Case";
    "transform_to_kebabcase", "editor.action.transformToKebabcase", "Transform to Kebab Case";
    "toggle_overtype", "editor.action.toggleOvertypeInsertMode", "Toggle Overtype/Insert Mode";
    "toggle_tab_moves_focus", "editor.action.toggleTabFocusMode", "Toggle Tab Key Moves Focus";
    "format_document", "editor.action.formatDocument", "Format Document";
    "format_selection", "editor.action.formatSelection", "Format Selection";

    // Finding in the open text
    "open_find", "actions.find", "Find";
    "open_replace", "editor.action.startFindReplaceAction", "Replace";
    "close_find", "closeFindWidget", "Close Find";
    "find_next", "editor.action.nextMatchFindAction", "Find Next";
    "find_prev", "editor.action.previousMatchFindAction", "Find Previous";
    "find_next_selection", "editor.action.nextSelectionMatchFindAction", "Find Next Selection";
    "select_all_matches", "editor.action.selectAllMatches", "Select All Matches";
    "replace_one", "editor.action.replaceOne", "Replace";
    "replace_all", "editor.action.replaceAll", "Replace All";
    "toggle_find_case", "toggleFindCaseSensitive", "Toggle Match Case";
    "toggle_find_word", "toggleFindWholeWord", "Toggle Match Whole Word";
    "toggle_find_regex", "toggleFindRegex", "Toggle Use Regular Expression";
    "toggle_find_in_selection", "toggleFindInSelection", "Toggle Find in Selection";
    "toggle_preserve_case", "togglePreserveCase", "Toggle Preserve Case";
    "history_previous", "history.showPrevious", "Show Previous Entry";
    "history_next", "history.showNext", "Show Next Entry";

    // Folding
    "fold_at_cursor", "editor.fold", "Fold";
    "unfold_at_cursor", "editor.unfold", "Unfold";
    "toggle_fold", "editor.toggleFold", "Toggle Fold";
    "fold_recursively", "editor.foldRecursively", "Fold Recursively";
    "unfold_recursively", "editor.unfoldRecursively", "Unfold Recursively";
    "fold_all", "editor.foldAll", "Fold All";
    "unfold_all", "editor.unfoldAll", "Unfold All";
    "fold_level_1", "editor.foldLevel1", "Fold Level 1";
    "fold_level_2", "editor.foldLevel2", "Fold Level 2";
    "fold_level_3", "editor.foldLevel3", "Fold Level 3";
    "fold_level_4", "editor.foldLevel4", "Fold Level 4";
    "fold_level_5", "editor.foldLevel5", "Fold Level 5";
    "fold_level_6", "editor.foldLevel6", "Fold Level 6";
    "fold_level_7", "editor.foldLevel7", "Fold Level 7";
    "fold_all_except", "editor.foldAllExcept", "Fold All Except Selected";
    "unfold_all_except", "editor.unfoldAllExcept", "Unfold All Except Selected";
    "fold_all_block_comments", "editor.foldAllBlockComments", "Fold All Block Comments";
    "fold_all_marker_regions", "editor.foldAllMarkerRegions", "Fold All Regions";
    "unfold_all_marker_regions", "editor.unfoldAllMarkerRegions", "Unfold All Regions";
    "go_to_parent_fold", "editor.gotoParentFold", "Go to Parent Fold";
    "go_to_next_fold", "editor.gotoNextFold", "Go to Next Folding Range";
    "go_to_previous_fold", "editor.gotoPreviousFold", "Go to Previous Folding Range";
    "fold_selection", "editor.createFoldingRangeFromSelection", "Create Folding Range from Selection";
    "remove_manual_folds", "editor.removeManualFoldingRanges", "Remove Manual Folding Ranges";

    // Code intelligence
    "trigger_completion", "editor.action.triggerSuggest", "Trigger Suggest";
    "accept_completion", "acceptSelectedSuggestion", "Accept Suggestion";
    "dismiss_completion", "hideSuggestWidget", "Hide Suggestions";
    "next_completion", "selectNextSuggestion", "Next Suggestion";
    "previous_completion", "selectPrevSuggestion", "Previous Suggestion";
    "parameter_hints", "editor.action.triggerParameterHints", "Trigger Parameter Hints";
    "close_parameter_hints", "closeParameterHints", "Close Parameter Hints";
    "accept_inline_suggestion", "editor.action.inlineSuggest.commit", "Accept Inline Suggestion";
    "hide_inline_suggestion", "editor.action.inlineSuggest.hide", "Hide Inline Suggestion";
    "insert_snippet", "editor.action.insertSnippet", "Insert Snippet";
    "next_snippet_place", "jumpToNextSnippetPlaceholder", "Next Snippet Placeholder";
    "previous_snippet_place", "jumpToPrevSnippetPlaceholder", "Previous Snippet Placeholder";
    "leave_snippet", "leaveSnippet", "Leave Snippet";
    "show_hover", "editor.action.showHover", "Show Hover";
    "go_to_definition", "editor.action.revealDefinition", "Go to Definition";
    "peek_definition", "editor.action.peekDefinition", "Peek Definition";
    "definition_to_side", "editor.action.revealDefinitionAside", "Open Definition to the Side";
    "go_to_implementation", "editor.action.goToImplementation", "Go to Implementations";
    "show_references", "editor.action.goToReferences", "Go to References";
    "go_to_declaration", "editor.action.revealDeclaration", "Go to Declaration";
    "go_to_type_definition", "editor.action.goToTypeDefinition", "Go to Type Definition";
    "peek_implementation", "editor.action.peekImplementation", "Peek Implementations";
    "peek_references", "editor.action.referenceSearch.trigger", "Peek References";
    "peek_type_definition", "editor.action.peekTypeDefinition", "Peek Type Definition";
    "find_references", "references-view.findReferences", "Find All References";
    "find_implementations", "references-view.findImplementations", "Find All Implementations";
    "next_reference", "references-view.next", "Go to Next Reference";
    "previous_reference", "references-view.prev", "Go to Previous Reference";
    "close_peek", "closeReferenceSearch", "Close Peek";
    "show_calls", "editor.showCallHierarchy", "Peek Call Hierarchy";
    "show_types", "editor.showTypeHierarchy", "Peek Type Hierarchy";
    "rename_symbol", "editor.action.rename", "Rename Symbol";
    "accept_rename", "acceptRenameInput", "Accept New Name";
    "cancel_rename", "cancelRenameInput", "Cancel Rename";
    "quick_fix", "editor.action.quickFix", "Quick Fix";
    "refactor", "editor.action.refactor", "Refactor";
    "organize_imports", "editor.action.organizeImports", "Organize Imports";
    "go_to_next_diagnostic", "editor.action.marker.nextInFiles", "Go to Next Problem";
    "go_to_prev_diagnostic", "editor.action.marker.prevInFiles", "Go to Previous Problem";
    "change_language", "workbench.action.editor.changeLanguageMode", "Change Language Mode";
    "copy_as_note_reference", "", "Copy as Note Reference";

    // Going somewhere
    "open_command_palette", "workbench.action.showCommands", "Show All Commands";
    "quick_open", "workbench.action.quickOpen", "Go to File or Note";
    "go_to_symbol_in_file", "workbench.action.gotoSymbol", "Go to Symbol in File";
    "go_to_symbol_in_workspace", "workbench.action.showAllSymbols", "Go to Symbol in Workspace";
    "go_to_line", "workbench.action.gotoLine", "Go to Line";
    "navigate_back", "workbench.action.navigateBack", "Go Back";
    "navigate_forward", "workbench.action.navigateForward", "Go Forward";
    "go_to_last_edit", "workbench.action.navigateToLastEditLocation", "Go to Last Edit Location";
    "open_recent", "workbench.action.openRecent", "Open Recent";
    "open_view", "workbench.action.quickOpenView", "Open View";

    // Files and notes
    "new_file", "workbench.action.files.newUntitledFile", "New Text File";
    "new_note", "", "New Note";
    "open_file", "workbench.action.files.openFile", "Open File";
    "open_folder", "workbench.action.files.openFolder", "Open Folder";
    "close_folder", "workbench.action.closeFolder", "Close Folder";
    "save", "workbench.action.files.save", "Save";
    "save_as", "workbench.action.files.saveAs", "Save As";
    "save_all", "saveAll", "Save All";
    "save_without_formatting", "workbench.action.files.saveWithoutFormatting", "Save Without Formatting";
    "copy_path", "workbench.action.files.copyPathOfActiveFile", "Copy Path of Active File";
    "reveal_in_explorer", "workbench.action.files.revealActiveFileInWindows", "Reveal Active File in File Explorer";
    "compare_with_saved", "workbench.files.action.compareWithSaved", "Compare Active File with Saved";
    "next_change", "workbench.action.compareEditor.nextChange", "Go to Next Change";
    "previous_change", "workbench.action.compareEditor.previousChange", "Go to Previous Change";
    "compare_inline", "toggle.diff.renderSideBySide", "Toggle Inline View";
    "compare_hide_unchanged", "diffEditor.toggleCollapseUnchangedRegions", "Toggle Collapse Unchanged Regions";
    "compare_blanks", "diffEditor.toggleIgnoreTrimWhitespace", "Toggle Ignore Leading and Trailing Whitespace";
    "compare_with_clipboard", "workbench.files.action.compareWithClipboard", "Compare Active File with Clipboard";
    "compare_files", "workbench.files.action.compareFileWith", "Compare Active File With...";
    "show_timeline", "timeline.focus", "Show Timeline";

    // The tree of files
    "explorer_new_file", "explorer.newFile", "New File…";
    "explorer_new_folder", "explorer.newFolder", "New Folder…";
    "explorer_open_to_side", "explorer.openToSide", "Open to the Side";
    "explorer_cut", "filesExplorer.cut", "Cut";
    "explorer_copy", "filesExplorer.copy", "Copy";
    "explorer_paste", "filesExplorer.paste", "Paste";
    "explorer_cancel_cut", "filesExplorer.cancelCut", "Cancel Cut";
    "explorer_rename", "renameFile", "Rename…";
    "explorer_delete", "moveFileToTrash", "Delete";
    "explorer_delete_for_good", "deleteFile", "Delete Permanently";
    "explorer_copy_path", "copyFilePath", "Copy Path";
    "explorer_copy_relative_path", "copyRelativeFilePath", "Copy Relative Path";
    "explorer_reveal", "revealFileInOS", "Reveal in File Explorer";
    "explorer_show_uses", "", "Show Notes That Use It";
    "explorer_terminal", "openInIntegratedTerminal", "Open in Integrated Terminal";
    "explorer_select_to_compare", "selectForCompare", "Select for Compare";
    "explorer_compare_with_selected", "compareFiles", "Compare with Selected";
    "explorer_compare_selected", "compareSelected", "Compare Selected";
    "explorer_find_in_folder", "filesExplorer.findInFolder", "Find in Folder…";
    "explorer_collapse_all", "workbench.files.action.collapseExplorerFolders", "Collapse Folders in Explorer";
    "explorer_refresh", "workbench.files.action.refreshFilesExplorer", "Refresh Explorer";
    "explorer_select_all", "list.selectAll", "Select All in Explorer";
    "add_folder", "workbench.action.addRootFolder", "Add Folder to Workspace…";
    "remove_folder", "removeRootFolder", "Remove Folder from Workspace";

    // Tabs, groups and windows
    "new_tab", "", "New Tab";
    "close_tab", "workbench.action.closeActiveEditor", "Close Tab";
    "close_group_tabs", "workbench.action.closeEditorsInGroup", "Close All Tabs in Group";
    "close_all_tabs", "workbench.action.closeAllEditors", "Close All Tabs";
    "close_saved_tabs", "workbench.action.closeUnmodifiedEditors", "Close Saved Tabs in Group";
    "reopen_closed_tab", "workbench.action.reopenClosedEditor", "Reopen Closed Tab";
    "keep_tab", "workbench.action.keepEditor", "Keep Tab Open";
    "pin_tab", "workbench.action.pinEditor", "Pin Tab";
    "next_recent_tab", "workbench.action.quickOpenPreviousRecentlyUsedEditorInGroup", "Next Recently Used Tab";
    "previous_recent_tab", "workbench.action.quickOpenLeastRecentlyUsedEditorInGroup", "Least Recently Used Tab";
    "next_tab", "workbench.action.nextEditor", "Next Tab";
    "previous_tab", "workbench.action.previousEditor", "Previous Tab";
    "open_tab_1", "workbench.action.openEditorAtIndex1", "Open Tab 1";
    "open_tab_2", "workbench.action.openEditorAtIndex2", "Open Tab 2";
    "open_tab_3", "workbench.action.openEditorAtIndex3", "Open Tab 3";
    "open_tab_4", "workbench.action.openEditorAtIndex4", "Open Tab 4";
    "open_tab_5", "workbench.action.openEditorAtIndex5", "Open Tab 5";
    "open_tab_6", "workbench.action.openEditorAtIndex6", "Open Tab 6";
    "open_tab_7", "workbench.action.openEditorAtIndex7", "Open Tab 7";
    "open_tab_8", "workbench.action.openEditorAtIndex8", "Open Tab 8";
    "open_last_tab", "workbench.action.lastEditorInGroup", "Open Last Tab";
    "move_tab_left", "workbench.action.moveEditorLeftInGroup", "Move Tab Left";
    "move_tab_right", "workbench.action.moveEditorRightInGroup", "Move Tab Right";
    "move_tab_to_next_group", "workbench.action.moveEditorToNextGroup", "Move Tab into Next Group";
    "move_tab_to_previous_group", "workbench.action.moveEditorToPreviousGroup", "Move Tab into Previous Group";
    "split", "workbench.action.splitEditor", "Split";
    "split_down", "workbench.action.splitEditorOrthogonal", "Split Down";
    "focus_group_1", "workbench.action.focusFirstEditorGroup", "Focus First Group";
    "focus_group_2", "workbench.action.focusSecondEditorGroup", "Focus Second Group";
    "focus_group_3", "workbench.action.focusThirdEditorGroup", "Focus Third Group";
    "focus_left_group", "workbench.action.focusLeftGroup", "Focus Left Group";
    "focus_right_group", "workbench.action.focusRightGroup", "Focus Right Group";
    "focus_above_group", "workbench.action.focusAboveGroup", "Focus Group Above";
    "focus_below_group", "workbench.action.focusBelowGroup", "Focus Group Below";
    "focus_next_part", "workbench.action.focusNextPart", "Focus Next Part";
    "focus_previous_part", "workbench.action.focusPreviousPart", "Focus Previous Part";
    "new_window", "workbench.action.newWindow", "New Window";
    "close_window", "workbench.action.closeWindow", "Close Window";
    "full_screen", "workbench.action.toggleFullScreen", "Toggle Full Screen";
    "zen_mode", "workbench.action.toggleZenMode", "Toggle Zen Mode";
    "leave_zen_mode", "workbench.action.exitZenMode", "Leave Zen Mode";
    "zoom_in", "workbench.action.zoomIn", "Zoom In";
    "zoom_out", "workbench.action.zoomOut", "Zoom Out";
    "zoom_reset", "workbench.action.zoomReset", "Reset Zoom";
    "toggle_word_wrap", "editor.action.toggleWordWrap", "Toggle Word Wrap";

    // Parts of the window
    "toggle_sidebar", "workbench.action.toggleSidebarVisibility", "Toggle Side Bar";
    "toggle_second_sidebar", "workbench.action.toggleAuxiliaryBar", "Toggle Second Side Bar";
    "toggle_panel", "workbench.action.togglePanel", "Toggle Panel";
    "show_explorer", "workbench.view.explorer", "Show Explorer";
    "show_outline", "outline.focus", "Show Outline";
    "focus_path_above_editor", "breadcrumbs.focusAndSelect", "Focus Breadcrumbs";
    "show_search", "workbench.action.findInFiles", "Search in Files and Notes";
    "replace_in_files", "workbench.action.replaceInFiles", "Replace in Files";
    "show_note_search", "", "Search in Notes";
    "show_note_links", "", "Show Links of the Note";
    "show_note_outline", "", "Show Headings of the Note";
    "quick_search", "workbench.action.quickTextSearch", "Search in Files While Typing";
    "show_todos", "", "Show TODO Comments";
    "show_source_control", "workbench.view.scm", "Show Source Control";
    "show_debug", "workbench.view.debug", "Show Run and Debug";
    "show_extensions", "workbench.view.extensions", "Show Extensions";
    "show_problems", "workbench.actions.view.problems", "Show Problems";
    "show_output", "workbench.action.output.toggleOutput", "Show Output";
    "show_messages", "notifications.showList", "Show Messages";
    "close_messages", "notifications.clearAll", "Close All Messages";
    "show_remarks", "workbench.action.focusCommentsPanel", "Show Remarks";
    "add_remark", "workbench.action.addComment", "Add Remark on These Lines";
    "next_remark", "editor.action.nextCommentThreadAction", "Go to Next Remark";
    "previous_remark", "editor.action.previousCommentThreadAction", "Go to Previous Remark";
    "toggle_remarks", "workbench.action.toggleEditorCommenting", "Show or Hide Remarks in Texts";
    "hide_remark", "workbench.action.hideComment", "Close Remark";
    "toggle_do_not_disturb", "notifications.toggleDoNotDisturbMode", "Toggle Do Not Disturb";
    "next_search_result", "search.action.focusNextSearchResult", "Go to Next Search Result";
    "previous_search_result", "search.action.focusPreviousSearchResult", "Go to Previous Search Result";
    "toggle_search_case", "toggleSearchCaseSensitive", "Toggle Search Match Case";
    "toggle_search_word", "toggleSearchWholeWord", "Toggle Search Whole Word";
    "toggle_search_regex", "toggleSearchRegex", "Toggle Search Regular Expression";
    "open_settings", "workbench.action.openSettings", "Open Settings";
    "open_shortcuts", "workbench.action.openGlobalKeybindings", "Open Keyboard Shortcuts";
    "select_theme", "workbench.action.selectTheme", "Choose Color Theme";
    "open_models", "", "Open Overview of Models";
    "open_health", "", "Open Health";
    "open_manual", "", "Open User Manual";

    // Terminal, tasks and debugging
    "toggle_terminal", "workbench.action.terminal.toggleTerminal", "Toggle Terminal";
    "new_terminal", "workbench.action.terminal.new", "New Terminal";
    "split_terminal", "workbench.action.terminal.split", "Split Terminal";
    "copy_in_terminal", "workbench.action.terminal.copySelection", "Copy in Terminal";
    "paste_in_terminal", "workbench.action.terminal.paste", "Paste into Terminal";
    "find_in_terminal", "workbench.action.terminal.focusFind", "Find in Terminal";
    "terminal_scroll_up", "workbench.action.terminal.scrollUpPage", "Scroll Terminal Page Up";
    "terminal_scroll_down", "workbench.action.terminal.scrollDownPage", "Scroll Terminal Page Down";
    "terminal_previous_command", "workbench.action.terminal.scrollToPreviousCommand", "Go to Previous Command";
    "terminal_next_command", "workbench.action.terminal.scrollToNextCommand", "Go to Next Command";
    "run_recent_command", "workbench.action.terminal.runRecentCommand", "Run Recent Command";
    "go_to_recent_folder", "workbench.action.terminal.goToRecentDirectory", "Go to Recent Folder";
    "next_terminal", "workbench.action.terminal.focusNext", "Next Terminal";
    "previous_terminal", "workbench.action.terminal.focusPrevious", "Previous Terminal";
    "next_terminal_pane", "workbench.action.terminal.focusNextPane", "Next Terminal Pane";
    "previous_terminal_pane", "workbench.action.terminal.focusPreviousPane", "Previous Terminal Pane";
    "terminal_suggestions", "workbench.action.terminal.triggerSuggest", "Show Suggestions in Terminal";
    "close_terminal", "workbench.action.terminal.kill", "Close Terminal";
    "rename_terminal", "workbench.action.terminal.rename", "Rename Terminal";
    "terminal_select_all", "workbench.action.terminal.selectAll", "Select All in Terminal";
    "new_terminal_with_profile", "workbench.action.terminal.newWithProfile", "New Terminal with Another Shell";
    "open_outside_terminal", "workbench.action.terminal.openNativeConsole", "Open a Terminal outside Handshake";
    "run_build_task", "workbench.action.tasks.build", "Run Build Task";
    "run_task", "workbench.action.tasks.runTask", "Run Task";
    "run_test_task", "workbench.action.tasks.test", "Run Test Task";
    "rerun_last_task", "workbench.action.tasks.reRunTask", "Rerun Last Task";
    "rerun_this_task", "workbench.action.tasks.rerunForActiveTerminal", "Rerun This Task";
    "stop_task", "workbench.action.tasks.terminate", "Stop Task";
    "run_file_in_terminal", "workbench.action.terminal.runActiveFile", "Run File in Terminal";
    "run_selection_in_terminal", "workbench.action.terminal.runSelectedText", "Run Selection in Terminal";
    "start_debugging", "workbench.action.debug.start", "Start Debugging";
    "run_without_debugging", "workbench.action.debug.run", "Run Without Debugging";
    "continue_debugging", "workbench.action.debug.continue", "Continue";
    "pause_debugging", "workbench.action.debug.pause", "Pause";
    "stop_debugging", "workbench.action.debug.stop", "Stop";
    "restart_debugging", "workbench.action.debug.restart", "Restart";
    "step_over", "workbench.action.debug.stepOver", "Step Over";
    "step_into", "workbench.action.debug.stepInto", "Step Into";
    "step_out", "workbench.action.debug.stepOut", "Step Out";
    "step_into_target", "editor.debug.action.stepIntoTargets", "Step Into Target";
    "run_to_cursor", "editor.debug.action.runToCursor", "Run to Cursor";
    "jump_to_cursor", "debug.jumpToCursor", "Jump to Cursor";
    "show_debug_value", "editor.debug.action.showDebugHover", "Show Value at Cursor";
    "toggle_breakpoint", "editor.debug.action.toggleBreakpoint", "Toggle Breakpoint";
    "toggle_inline_breakpoint", "editor.debug.action.toggleInlineBreakpoint", "Toggle Inline Breakpoint";

    // Notes
    "toggle_reading_view", "", "Toggle Reading View";
    "toggle_bold", "", "Bold";
    "toggle_italic", "", "Italic";
    "toggle_underline", "", "Underline";
    "toggle_strike", "", "Strikethrough";
    "toggle_code", "", "Inline Code";
    "toggle_highlight", "", "Highlight";
    "toggle_source_view", "", "Toggle Live Preview/Source Mode";
    "highlight_red", "", "Highlight in Red";
    "highlight_orange", "", "Highlight in Orange";
    "highlight_yellow", "", "Highlight in Yellow";
    "highlight_green", "", "Highlight in Green";
    "highlight_blue", "", "Highlight in Blue";
    "highlight_purple", "", "Highlight in Purple";
    "insert_callout", "", "Insert Callout";
    "change_callout_type", "", "Change Callout Type";
    "toggle_callout_fold", "", "Fold or Unfold Callout";
    "insert_footnote", "", "Insert Footnote";
    "insert_inline_footnote", "", "Insert Inline Footnote";
    "renumber_footnotes", "", "Renumber Footnotes";
    "show_footnotes", "", "Show Footnotes";
    "split_reading_view", "", "Open Reading View Beside";
    "insert_link", "", "Insert Link";
    "follow_link", "", "Follow Link Under Cursor";
    "follow_link_in_new_tab", "", "Open Link Under Cursor in New Tab";
    "set_paragraph", "", "Paragraph";
    "set_heading_1", "", "Heading 1";
    "set_heading_2", "", "Heading 2";
    "set_heading_3", "", "Heading 3";
    "set_heading_4", "", "Heading 4";
    "set_heading_5", "", "Heading 5";
    "set_heading_6", "", "Heading 6";
    "set_blockquote", "", "Quote";
    "set_code_block", "", "Code Block";
    "insert_horizontal_rule", "", "Horizontal Rule";
    "toggle_bullet_list", "", "Bullet List";
    "toggle_ordered_list", "", "Numbered List";
    "toggle_task_list", "", "Checklist";
    "toggle_task_item_checked", "", "Check or Uncheck Item";
    "sink_list_item", "", "Indent List Item";
    "lift_list_item", "", "Outdent List Item";
    "insert_paragraph_break", "", "New Paragraph";
    "delete_paragraph", "", "Delete Paragraph";
    "toggle_note_comment", "", "Toggle Comment";
    "add_property", "", "Add Property";
    "insert_table", "", "Insert Table";
    "add_row_before", "", "Add Table Row Before";
    "add_row_after", "", "Add Table Row After";
    "delete_row", "", "Delete Table Row";
    "add_col_before", "", "Add Table Column Before";
    "add_col_after", "", "Add Table Column After";
    "delete_col", "", "Delete Table Column";
    "delete_table", "", "Delete Table";
    "toggle_header_row", "", "Toggle Table Header Row";
    "open_graph", "", "Open Graph";
    "open_daily_note", "", "Open Today's Note";
}
