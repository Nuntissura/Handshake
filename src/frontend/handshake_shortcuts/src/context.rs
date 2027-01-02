use std::collections::HashMap;

/// What a name of a condition stands for at the moment.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Yes,
    Text(String),
    Number(f64),
    List(Vec<String>),
}

/// Where the person works, as the conditions of shortcuts ask for it. A name that is not set does not hold.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Context(HashMap<&'static str, Value>);

impl Context {
    /// The names that hold, out of [`NAMES`].
    pub fn of(names: &[&'static str]) -> Self {
        Self(names.iter().map(|name| (*name, Value::Yes)).collect())
    }

    pub fn set(&mut self, name: &'static str, value: Value) {
        self.0.insert(name, value);
    }

    /// Whether the person is here now; `name` is out of [`NAMES`].
    pub fn holds(&self, name: &str) -> bool {
        matches!(self.get(name), Some(Value::Yes))
    }

    pub(crate) fn get(&self, name: &str) -> Option<&Value> {
        self.0.get(name)
    }
}

/// Of these places the person is in one at a time at most.
pub(crate) const PLACES: &[&str] =
    &["editorTextFocus", "noteFocus", "terminalFocus", "listFocus", "canvasFocus", "graphFocus", "findInputFocussed"];

/// The names a host sets and a condition may use, with what they mean. Those of VS Code have its name.
pub const NAMES: &[(&str, &str)] = &[
    ("editorTextFocus", "the cursor is in code"),
    ("noteFocus", "the cursor is in the text of a note"),
    ("noteReading", "a note is open in reading view"),
    ("terminalFocus", "the keyboard is in a terminal"),
    ("listFocus", "the keyboard is in a list or tree"),
    ("filesExplorerFocus", "the keyboard is in the tree of files"),
    ("canvasFocus", "the keyboard is on a canvas"),
    ("graphFocus", "the keyboard is on a graph"),
    ("findInputFocussed", "the cursor is in the find or replace field"),
    ("replaceInputFocussed", "the cursor is in the replace field"),
    ("noteSearchFocus", "the keyboard is in the search of the notes"),
    ("searchInputBoxFocus", "the cursor is in the field for searching the folder"),
    ("textInputFocus", "the cursor is in a text"),
    ("inputFocus", "the cursor is in a text or a field"),
    ("editorReadonly", "the code cannot be changed here"),
    ("editorHasSelection", "code is selected"),
    ("editorHasMultipleSelections", "there are several cursors"),
    ("editorColumnSelection", "column selection mode is on"),
    ("editorLangId", "the language of the code"),
    ("findWidgetVisible", "the find bar is open"),
    ("suggestWidgetVisible", "suggestions are shown"),
    ("enterMakesNewLine", "Enter does not take a suggestion"),
    ("parameterHintsVisible", "the parameters of a call are shown"),
    ("referenceSearchVisible", "code is peeked at inside the editor"),
    ("reference-list.hasResult", "there is a list of references"),
    ("inCompare", "two versions of a text are compared"),
    ("breadcrumbsVisible", "the path stands above the editor"),
    ("renameInputVisible", "the field for a new name is open"),
    ("remarkFocus", "the keyboard is in a remark"),
    ("inSnippetMode", "a snippet is being filled in"),
    ("inlineSuggestionVisible", "a suggested text is shown in the line"),
    ("noteInList", "the cursor is in a list of a note"),
    ("terminalSplitPaneActive", "the terminal stands beside another one in the same tab"),
    ("taskTerminalActive", "the terminal shows the output of a task"),
    ("terminalTextSelected", "text in the terminal is selected"),
    ("hasSearchResult", "there are search results"),
    ("inDebugMode", "a program is being debugged"),
    ("disassemblyViewFocus", "the keyboard is in the disassembly of a program"),
    ("debugState", "what the debugged program does: inactive, running or stopped"),
    ("inQuickOpen", "a list to choose from is open"),
    ("searchBarFocus", "the keyboard is in the search bar"),
    ("inZenMode", "only the text is shown"),
    ("resourceExtname", "the extension of the open file, with its dot"),
    ("resourceFilename", "the name of the open file"),
];
