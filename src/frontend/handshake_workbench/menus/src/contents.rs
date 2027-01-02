//! The contents of the menus, by the names of the commands.

use crate::Spot;

pub(crate) enum Entry {
    Command(&'static str),
    Menu(&'static str, &'static [Entry]),
    Line,
}

use Entry::{Command as C, Line, Menu};

const COLOURS: &[Entry] = &[
    C("highlight_red"), C("highlight_orange"), C("highlight_yellow"), C("highlight_green"), C("highlight_blue"),
    C("highlight_purple"),
];

const INSERT: &[Entry] = &[
    C("insert_link"), C("insert_table"), C("set_code_block"), C("insert_horizontal_rule"), C("insert_callout"),
    C("insert_footnote"), C("insert_inline_footnote"), C("add_property"),
];

pub(crate) const BAR: &[(&str, char, &[Entry])] = &[
    ("File", 'F', FILE),
    ("Edit", 'E', EDIT),
    ("Selection", 'S', SELECTION),
    ("View", 'V', VIEW),
    ("Go", 'G', GO),
    ("Run", 'R', RUN),
    ("Terminal", 'T', TERMINAL),
    ("Help", 'H', HELP),
];

const FILE: &[Entry] = &[
    C("new_file"), C("new_note"), C("new_window"), Line,
    C("open_file"), C("open_folder"), C("add_folder"), C("open_recent"), C("open_daily_note"), Line,
    C("save"), C("save_as"), C("save_all"), C("save_without_formatting"), Line,
    Menu("Preferences", &[C("open_settings"), C("open_shortcuts"), C("select_theme")]), Line,
    C("compare_with_saved"), C("reveal_in_explorer"), C("copy_path"), Line,
    C("close_tab"), C("close_folder"), C("close_window"),
];

const EDIT: &[Entry] = &[
    C("undo"), C("redo"), C("undo_across_panes"), Line,
    C("cut"), C("copy"), C("paste"), C("paste_plain"), Line,
    C("open_find"), C("open_replace"), C("show_search"), C("replace_in_files"), Line,
    C("toggle_comment"), C("toggle_block_comment"), C("format_document"), C("format_selection"),
    Menu("Lines", &[
        C("join_lines"), C("sort_lines_ascending"), C("sort_lines_descending"), C("trim_trailing_whitespace"), C("delete_line"),
    ]),
    Menu("Letters", &[
        C("transform_to_uppercase"), C("transform_to_lowercase"), C("transform_to_titlecase"), C("transform_to_snakecase"),
        C("transform_to_camelcase"), C("transform_to_pascalcase"), C("transform_to_kebabcase"),
    ]),
    Menu("Note", &[
        C("toggle_bold"), C("toggle_italic"), C("toggle_underline"), C("toggle_strike"), C("toggle_code"), C("toggle_highlight"),
        Menu("Highlight Colour", COLOURS), C("toggle_note_comment"), Line,
        C("set_paragraph"), C("set_heading_1"), C("set_heading_2"), C("set_heading_3"), C("set_heading_4"), C("set_heading_5"),
        C("set_heading_6"), C("set_blockquote"), C("set_code_block"), Line,
        C("toggle_bullet_list"), C("toggle_ordered_list"), C("toggle_task_list"), Line,
        Menu("Insert", INSERT), C("change_callout_type"), C("toggle_callout_fold"), Line,
        C("show_footnotes"), C("renumber_footnotes"),
    ]),
];

const SELECTION: &[Entry] = &[
    C("select_all"), C("expand_selection"), C("shrink_selection"), C("select_lines"), Line,
    C("copy_line_up"), C("copy_line_down"), C("move_line_up"), C("move_line_down"), C("duplicate_line"), Line,
    C("add_cursor_above"), C("add_cursor_below"), C("carets_at_line_ends"), C("select_next_occurrence"),
    C("select_all_occurrences"), C("undo_cursors"), Line,
    C("toggle_column_selection"),
];

const VIEW: &[Entry] = &[
    C("open_command_palette"), C("open_view"), Line,
    Menu("Appearance", &[
        C("full_screen"), C("zen_mode"), Line,
        C("toggle_sidebar"), C("toggle_second_sidebar"), C("toggle_panel"), Line,
        C("zoom_in"), C("zoom_out"), C("zoom_reset"),
    ]),
    Menu("Layout", &[
        C("split"), C("split_down"), Line,
        C("focus_left_group"), C("focus_right_group"), C("focus_above_group"), C("focus_below_group"), Line,
        C("move_tab_to_next_group"), C("move_tab_to_previous_group"),
    ]),
    Line,
    C("show_explorer"), C("show_search"), C("show_source_control"), C("show_debug"), C("open_graph"), C("open_models"), Line,
    C("show_problems"), C("show_output"), C("show_messages"), C("show_remarks"), C("toggle_terminal"), Line,
    C("toggle_reading_view"), C("toggle_source_view"), C("split_reading_view"), C("toggle_word_wrap"),
    Menu("Folding", &[
        C("toggle_fold"), C("fold_recursively"), C("unfold_recursively"), C("fold_all"), C("unfold_all"),
        C("fold_all_block_comments"), C("fold_all_marker_regions"), C("unfold_all_marker_regions"),
    ]),
];

const GO: &[Entry] = &[
    C("navigate_back"), C("navigate_forward"), C("go_to_last_edit"), Line,
    Menu("Switch Tab", &[
        C("next_tab"), C("previous_tab"), C("next_recent_tab"), C("previous_recent_tab"), C("reopen_closed_tab"),
    ]),
    Menu("Switch Group", &[C("focus_group_1"), C("focus_group_2"), C("focus_group_3")]),
    Line,
    C("quick_open"), C("go_to_symbol_in_workspace"), C("go_to_symbol_in_file"), C("go_to_line"), C("jump_to_bracket"), Line,
    C("go_to_definition"), C("go_to_implementation"), C("show_references"), C("follow_link"), Line,
    C("go_to_next_diagnostic"), C("go_to_prev_diagnostic"),
];

const RUN: &[Entry] = &[
    C("start_debugging"), C("run_without_debugging"), C("stop_debugging"), C("restart_debugging"), Line,
    C("continue_debugging"), C("pause_debugging"), C("step_over"), C("step_into"), C("step_out"), C("run_to_cursor"), Line,
    C("toggle_breakpoint"), C("toggle_inline_breakpoint"),
];

const TERMINAL: &[Entry] = &[
    C("new_terminal"), C("split_terminal"), C("find_in_terminal"), Line,
    C("run_task"), C("run_build_task"), C("run_test_task"), C("rerun_last_task"), C("stop_task"), Line,
    C("run_file_in_terminal"), C("run_selection_in_terminal"),
];

const HELP: &[Entry] = &[C("open_manual"), C("open_command_palette"), C("open_shortcuts"), Line, C("open_health")];

pub(crate) fn spot(spot: Spot) -> &'static [Entry] {
    match spot {
        Spot::CodeText => &[
            C("go_to_definition"), C("go_to_implementation"), C("show_references"), C("peek_definition"), Line,
            C("rename_symbol"), C("change_all_occurrences"), C("quick_fix"), C("refactor"), C("format_document"),
            C("format_selection"), Line,
            C("cut"), C("copy"), C("paste"), C("copy_as_note_reference"), C("add_remark"), Line,
            C("run_to_cursor"), C("toggle_breakpoint"), C("run_selection_in_terminal"), Line,
            C("open_command_palette"),
        ],
        Spot::NoteText => &[
            C("follow_link"), C("follow_link_in_new_tab"), C("insert_link"), Line,
            C("cut"), C("copy"), C("paste"), C("paste_plain"), Line,
            Menu("Letters", &[
                C("toggle_bold"), C("toggle_italic"), C("toggle_underline"), C("toggle_strike"), C("toggle_code"),
                C("toggle_highlight"), Menu("Highlight Colour", COLOURS), C("toggle_note_comment"),
            ]),
            Menu("Paragraph", &[
                C("set_paragraph"), C("set_heading_1"), C("set_heading_2"), C("set_heading_3"), C("set_heading_4"),
                C("set_heading_5"), C("set_heading_6"), C("set_blockquote"), C("toggle_bullet_list"), C("toggle_ordered_list"),
                C("toggle_task_list"),
            ]),
            Menu("Insert", INSERT), C("change_callout_type"), C("toggle_callout_fold"), Line,
            C("show_footnotes"), C("renumber_footnotes"), C("add_remark"), Line,
            C("toggle_reading_view"), C("toggle_source_view"), C("split_reading_view"), C("open_command_palette"),
        ],
        Spot::NoteTable => &[
            C("add_row_before"), C("add_row_after"), C("delete_row"), Line,
            C("add_col_before"), C("add_col_after"), C("delete_col"), Line,
            C("toggle_header_row"), C("delete_table"), Line,
            C("cut"), C("copy"), C("paste"),
        ],
        Spot::Tab => &[
            C("close_tab"), C("close_group_tabs"), C("close_saved_tabs"), C("close_all_tabs"), C("reopen_closed_tab"), Line,
            C("keep_tab"), C("pin_tab"), Line,
            C("split"), C("split_down"), C("move_tab_to_next_group"), Line,
            C("copy_path"), C("reveal_in_explorer"), C("compare_with_saved"),
        ],
        Spot::TabsMore => &[
            C("split"), C("split_down"), Line,
            C("close_saved_tabs"), C("close_group_tabs"), C("reopen_closed_tab"), Line,
            C("toggle_word_wrap"), C("toggle_reading_view"), C("change_language"), C("format_document"),
        ],
        Spot::FileTree => &[
            C("explorer_new_file"), C("explorer_new_folder"), C("explorer_open_to_side"), C("explorer_reveal"),
            C("explorer_show_uses"), C("explorer_terminal"), Line,
            C("add_folder"), C("remove_folder"), Line,
            C("explorer_find_in_folder"), Line,
            C("explorer_select_to_compare"), C("explorer_compare_with_selected"), C("explorer_compare_selected"), Line,
            C("explorer_cut"), C("explorer_copy"), C("explorer_paste"), Line,
            C("explorer_copy_path"), C("explorer_copy_relative_path"), Line,
            C("explorer_rename"), C("explorer_delete"),
        ],
        Spot::Terminal => &[
            C("copy_in_terminal"), C("paste_in_terminal"), C("find_in_terminal"), Line,
            C("new_terminal"), C("split_terminal"), Line,
            C("terminal_previous_command"), C("terminal_next_command"),
        ],
    }
}
