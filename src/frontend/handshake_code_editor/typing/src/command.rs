//! The commands by name. Their keys are in `handshake_shortcuts`, under the same names.

use handshake_code_editor_selection::ColumnStep;

use crate::case::Case;
use crate::{Place, Typing};

macro_rules! commands {
    ($($(#[$note:meta])* $name:ident, $id:literal, $label:literal;)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum Command {
            $($(#[$note])* $name,)*
        }

        impl Command {
            pub const ALL: &'static [Command] = &[$(Command::$name,)*];

            /// The stable name for shortcuts, settings and models.
            pub fn id(self) -> &'static str {
                match self { $(Command::$name => $id,)* }
            }

            /// The name that the person sees.
            pub fn label(self) -> &'static str {
                match self { $(Command::$name => $label,)* }
            }
        }
    };
}

commands! {
    DeleteLeft, "delete_left", "Delete Left";
    DeleteRight, "delete_right", "Delete Right";
    DeleteWordLeft, "delete_word_left", "Delete Word Left";
    DeleteWordRight, "delete_word_right", "Delete Word Right";
    /// What Cut takes away. The host first puts [`crate::copy_text`] on the clipboard.
    Cut, "cut", "Cut";
    NewLine, "insert_newline", "Insert Line Break";
    LineBelow, "insert_line_below", "Insert Line Below";
    LineAbove, "insert_line_above", "Insert Line Above";
    Tab, "insert_tab", "Insert Tab";
    IndentLines, "indent_line", "Indent Line";
    OutdentLines, "dedent_line", "Outdent Line";
    ToggleLineComment, "toggle_comment", "Toggle Line Comment";
    ToggleBlockComment, "toggle_block_comment", "Toggle Block Comment";
    MoveLinesUp, "move_line_up", "Move Line Up";
    MoveLinesDown, "move_line_down", "Move Line Down";
    CopyLinesUp, "copy_line_up", "Copy Line Up";
    CopyLinesDown, "copy_line_down", "Copy Line Down";
    Duplicate, "duplicate_line", "Duplicate Selection";
    DeleteLines, "delete_line", "Delete Line";
    JoinLines, "join_lines", "Join Lines";
    SortAscending, "sort_lines_ascending", "Sort Lines Ascending";
    SortDescending, "sort_lines_descending", "Sort Lines Descending";
    TrimLineEnds, "trim_trailing_whitespace", "Trim Trailing Whitespace";
    UpperCase, "transform_to_uppercase", "Transform to Uppercase";
    LowerCase, "transform_to_lowercase", "Transform to Lowercase";
    TitleCase, "transform_to_titlecase", "Transform to Title Case";
    SnakeCase, "transform_to_snakecase", "Transform to Snake Case";
    CamelCase, "transform_to_camelcase", "Transform to Camel Case";
    PascalCase, "transform_to_pascalcase", "Transform to Pascal Case";
    KebabCase, "transform_to_kebabcase", "Transform to Kebab Case";
    ToggleOvertype, "toggle_overtype", "Toggle Overtype/Insert Mode";
    Home, "move_cursor_line_start", "Move to Line Start";
    SelectHome, "select_line_start", "Select to Line Start";
    SelectLines, "select_lines", "Expand Line Selection";
    CaretsAtLineEnds, "carets_at_line_ends", "Add Cursors to Line Ends";
    SelectNextOccurrence, "select_next_occurrence", "Add Selection to Next Find Match";
    SkipOccurrence, "skip_occurrence", "Move Last Selection to Next Find Match";
    SelectAllOccurrences, "select_all_occurrences", "Select All Occurrences";
    UndoCursors, "undo_cursors", "Cursor Undo";
    RedoCursors, "redo_cursors", "Cursor Redo";
    Expand, "expand_selection", "Expand Selection";
    Shrink, "shrink_selection", "Shrink Selection";
    JumpToBracket, "jump_to_bracket", "Go to Bracket";
    SelectToBracket, "select_to_bracket", "Select to Bracket";
    ColumnLeft, "column_select_left", "Column Select Left";
    ColumnRight, "column_select_right", "Column Select Right";
    ColumnUp, "column_select_up", "Column Select Up";
    ColumnDown, "column_select_down", "Column Select Down";
    /// Until it is switched off, the mouse and Shift with an arrow key select columns.
    ToggleColumnMode, "toggle_column_selection", "Column Selection Mode";
}

impl Typing {
    pub(crate) fn dispatch(&mut self, command: Command, place: &mut Place) -> usize {
        let width = place.indent.width.max(1);
        match command {
            Command::DeleteLeft => return self.delete_left(place),
            Command::DeleteRight => return self.delete_right(place),
            Command::DeleteWordLeft => return self.delete_word(true, place),
            Command::DeleteWordRight => return self.delete_word(false, place),
            Command::Cut => return self.cut(place),
            Command::NewLine => return self.new_line(place),
            Command::LineBelow => return self.line_below(place),
            Command::LineAbove => return self.line_above(place),
            Command::Tab => return self.tab(place),
            Command::IndentLines => return self.indent_lines(place),
            Command::OutdentLines => return self.outdent_lines(place),
            Command::ToggleLineComment => return self.toggle_line_comment(place),
            Command::ToggleBlockComment => return self.toggle_block_comment(place),
            Command::MoveLinesUp => return self.move_lines(true, place),
            Command::MoveLinesDown => return self.move_lines(false, place),
            Command::CopyLinesUp => return self.copy_lines(true, place),
            Command::CopyLinesDown => return self.copy_lines(false, place),
            Command::Duplicate => return self.duplicate(place),
            Command::DeleteLines => return self.delete_lines(place),
            Command::JoinLines => return self.join_lines(place),
            Command::SortAscending => return self.sort_lines(false, place),
            Command::SortDescending => return self.sort_lines(true, place),
            Command::TrimLineEnds => return self.trim_line_ends(place),
            Command::UpperCase => return self.change_case(Case::Upper, place),
            Command::LowerCase => return self.change_case(Case::Lower, place),
            Command::TitleCase => return self.change_case(Case::Title, place),
            Command::SnakeCase => return self.change_case(Case::Snake, place),
            Command::CamelCase => return self.change_case(Case::Camel, place),
            Command::PascalCase => return self.change_case(Case::Pascal, place),
            Command::KebabCase => return self.change_case(Case::Kebab, place),
            _ => {}
        }
        // The rest leaves the text as it is.
        let (selections, buffer) = (&mut *place.selections, &*place.buffer);
        match command {
            Command::ToggleOvertype => self.overtype = !self.overtype,
            Command::Home => selections.move_home(false, buffer),
            Command::SelectHome => selections.move_home(true, buffer),
            Command::SelectLines => selections.select_lines(buffer),
            Command::CaretsAtLineEnds => selections.carets_at_line_ends(buffer),
            Command::SelectNextOccurrence => _ = selections.select_next_occurrence(buffer),
            Command::SkipOccurrence => _ = selections.skip_occurrence(buffer),
            Command::SelectAllOccurrences => _ = selections.select_all_occurrences(buffer),
            Command::UndoCursors => _ = selections.undo_cursors(buffer),
            Command::RedoCursors => _ = selections.redo_cursors(buffer),
            Command::Expand => _ = selections.expand(place.tree, buffer),
            Command::Shrink => _ = selections.shrink(buffer),
            Command::JumpToBracket => selections.jump_to_bracket(false, buffer),
            Command::SelectToBracket => selections.jump_to_bracket(true, buffer),
            Command::ToggleColumnMode => {
                selections.column_mode = match selections.column_mode {
                    Some(_) => None,
                    None => Some(width),
                }
            }
            Command::ColumnLeft => selections.grow_block(ColumnStep::Left, width, buffer),
            Command::ColumnRight => selections.grow_block(ColumnStep::Right, width, buffer),
            Command::ColumnUp => selections.grow_block(ColumnStep::Up(1), width, buffer),
            Command::ColumnDown => selections.grow_block(ColumnStep::Down(1), width, buffer),
            _ => {}
        }
        0
    }
}
