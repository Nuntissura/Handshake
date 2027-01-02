//! How a text looks: for `handshake_text_look`.

use std::time::Duration;

use handshake_settings_registry::{Kind, Place, Setting};
use handshake_settings_values::Settings;
use handshake_text_look::{Blanks, CaretShape, CurrentLine, Numbers, Options, Pairs, Wrap, SIZES};
use serde_json::{json, Value};

/// A wider line is not laid out.
const MOST_COLUMNS: i64 = 10_000;

const BARS: &[(&str, &str)] = &[("auto", "When the text is longer"), ("hidden", "Never")];

const CARETS: &[(&str, &str)] = &[
    ("line", "A bar"),
    ("line-thin", "A thin bar"),
    ("block", "A block"),
    ("block-outline", "The edge of a block"),
    ("underline", "A line under the letter"),
    ("underline-thin", "A thin line under the letter"),
];

pub fn settings() -> Vec<Setting> {
    let start = Options::default();
    let new = |key, kind, start: Value, name, explanation| {
        Setting::new(key, Place::Editor, kind, start, name, explanation, "handshake_text_pane: set_options").per_language()
    };
    let size = Kind::Number { least: f64::from(*SIZES.start()), most: f64::from(*SIZES.end()) };
    let columns = Kind::Whole { least: 1, most: MOST_COLUMNS };
    vec![
        new("editor.fontSize", size, json!(start.size), "Size of the letters", "In pixels.").other_words("font size text"),
        new(
            "editor.fontWeight",
            Kind::Choice(&[("normal", "Normal"), ("bold", "Bold")]),
            json!("normal"),
            "Weight of the letters",
            "Whether all letters are bold.",
        )
        .other_words("font bold"),
        new(
            "editor.lineHeight",
            Kind::Number { least: 0.0, most: 150.0 },
            json!(start.line_height),
            "Height of a line",
            "0 fits it to the letters. A number under 8 is that many times the size of the letters, a larger one is pixels.",
        )
        .other_words("line spacing"),
        new(
            "editor.lineNumbers",
            Kind::Choice(&[
                ("on", "On"),
                ("off", "Off"),
                ("relative", "How far a line is from the cursor"),
                ("interval", "Every tenth line"),
            ]),
            json!("on"),
            "Line numbers",
            "The numbers beside the lines.",
        ),
        new(
            "editor.folding",
            Kind::OnOff,
            json!(start.folds),
            "Arrows for folding",
            "Beside a line that can be folded stands an arrow.",
        )
        .other_words("fold collapse code"),
        new(
            "editor.renderLineHighlight",
            Kind::Choice(&[
                ("none", "Nowhere"),
                ("gutter", "Beside the line"),
                ("line", "On the line"),
                ("all", "Beside and on the line"),
            ]),
            json!("line"),
            "Mark the line of the cursor",
            "Where the line with the cursor has another background.",
        )
        .other_words("current line highlight"),
        new(
            "editor.rulers",
            Kind::list(columns.clone()),
            json!(start.rulers),
            "Rulers",
            "Vertical lines behind these columns.",
        )
        .other_words("column guide print margin"),
        new(
            "editor.renderWhitespace",
            Kind::Choice(&[
                ("none", "Never"),
                ("boundary", "All but single spaces between words"),
                ("selection", "In selected text"),
                ("trailing", "At the end of a line"),
                ("all", "Always"),
            ]),
            json!("selection"),
            "Show spaces and tabs",
            "Spaces are shown as dots and tabs as arrows.",
        )
        .other_words("whitespace invisible characters"),
        new(
            "editor.guides.indentation",
            Kind::OnOff,
            json!(start.guides),
            "Lines at the indents",
            "Vertical lines show how deep a line is indented.",
        )
        .other_words("indent guides"),
        new(
            "editor.guides.highlightActiveIndentation",
            Kind::OnOff,
            json!(start.active_guide),
            "Mark the indent of the cursor",
            "The line at the indent around the cursor stands out.",
        )
        .other_words("indent guides active"),
        new(
            "editor.wordWrap",
            Kind::Choice(&[
                ("off", "Off"),
                ("on", "At the edge of the view"),
                ("wordWrapColumn", "Behind the chosen column"),
                ("bounded", "Behind the chosen column or at the edge, whichever comes first"),
            ]),
            json!("off"),
            "Wrap long lines",
            "Long lines go on in the next row.",
        )
        .other_words("word wrap soft"),
        new("editor.wordWrapColumn", columns, json!(80), "Column for wrapping", "Lines can wrap behind this column."),
        new(
            "editor.scrollBeyondLastLine",
            Kind::OnOff,
            json!(start.beyond_last),
            "Scroll past the end",
            "The last line can go up to the top of the view.",
        ),
        new(
            "editor.matchBrackets",
            Kind::Choice(&[
                ("always", "The pair at or around the cursor"),
                ("near", "The pair at the cursor"),
                ("never", "Never"),
            ]),
            json!("always"),
            "Mark matching brackets",
            "The two brackets that belong together get a frame.",
        ),
        new(
            "editor.bracketPairColorization.enabled",
            Kind::OnOff,
            json!(start.bracket_colors),
            "Colour brackets",
            "Brackets have a colour for how deep they are.",
        )
        .other_words("bracket pair colorization rainbow"),
        new(
            "editor.occurrencesHighlight",
            Kind::Choice(&[("singleFile", "In this file"), ("off", "Off")]),
            json!("singleFile"),
            "Mark the same words",
            "The other places with the word at the cursor, or with the selected text, are marked.",
        )
        .other_words("occurrences selection highlight"),
        new(
            "editor.dragAndDrop",
            Kind::OnOff,
            json!(start.drag_text),
            "Drag text",
            "Selected text can be dragged to another place. With Ctrl it is copied.",
        )
        .other_words("drag and drop move"),
        new("editor.cursorStyle", Kind::Choice(CARETS), json!("line"), "Cursor", "What the cursor looks like.")
            .other_words("caret"),
        new(
            "editor.overtypeCursorStyle",
            Kind::Choice(CARETS),
            json!("block"),
            "Cursor while replacing",
            "What the cursor looks like while typing replaces text.",
        )
        .other_words("caret overtype insert"),
        new(
            "editor.cursorWidth",
            Kind::Number { least: 0.0, most: 20.0 },
            json!(start.caret_width),
            "Width of the cursor",
            "In pixels, for a cursor that is a bar. 0 for the usual width.",
        )
        .other_words("caret"),
        new(
            "editor.cursorBlinking",
            Kind::Choice(&[("blink", "On"), ("solid", "Off")]),
            json!("blink"),
            "Blinking cursor",
            "The cursor never blinks when less motion is asked for.",
        )
        .other_words("caret"),
        new(
            "editor.mouseWheelScrollSensitivity",
            Kind::Number { least: 0.1, most: 20.0 },
            json!(start.wheel),
            "Speed of the mouse wheel",
            "The text scrolls this many times as far.",
        ),
        new(
            "editor.mouseWheelZoom",
            Kind::OnOff,
            json!(start.wheel_zoom),
            "Zoom with the mouse wheel",
            "Ctrl and the mouse wheel change the size of the letters.",
        ),
        new(
            "editor.fastScrollSensitivity",
            Kind::Number { least: 1.0, most: 50.0 },
            json!(start.fast_wheel),
            "Speed of the mouse wheel with Alt",
            "While Alt is down the text scrolls this many times as far.",
        ),
        new(
            "editor.hover.enabled",
            Kind::Choice(&[("on", "On"), ("off", "Off")]),
            json!("on"),
            "Explain what is under the pointer",
            "Also the values of names while a program is debugged.",
        )
        .other_words("hover tooltip"),
        new(
            "editor.hover.delay",
            Kind::Whole { least: 0, most: 10_000 },
            json!(300),
            "Wait before explaining",
            "So many milliseconds the pointer rests first.",
        )
        .other_words("hover tooltip"),
        new(
            "editor.multiCursorModifier",
            Kind::Choice(&[("alt", "Alt"), ("ctrlCmd", "Ctrl")]),
            json!("alt"),
            "Key for more cursors",
            "With this key a click adds a cursor. With the other one, of Ctrl and Alt, a click goes where a name or link leads.",
        )
        .other_words("multi cursor modifier"),
        new(
            "editor.emptySelectionClipboard",
            Kind::OnOff,
            json!(start.copies_line),
            "Copy the whole line when nothing is selected",
            "Also for cutting.",
        ),
        new(
            "editor.contextmenu",
            Kind::OnOff,
            json!(start.has_menu),
            "Menu of the right mouse button",
            "In the text of files.",
        )
        .other_words("context menu"),
        new(
            "editor.cursorSurroundingLines",
            Kind::Whole { least: 0, most: 100 },
            json!(start.around_caret),
            "Lines in sight around the cursor",
            "So many lines stay in sight above and below the cursor when it moves with the keyboard.",
        )
        .other_words("scroll off surrounding"),
        new(
            "editor.columnSelection",
            Kind::OnOff,
            json!(start.selects_block),
            "Select blocks with the mouse",
            "Dragging selects a block of columns. Otherwise hold Shift and Alt for that, or the middle button.",
        )
        .other_words("column selection box"),
        new(
            "editor.renderLineHighlightOnlyWhenFocus",
            Kind::OnOff,
            json!(start.line_when_focused),
            "Mark the line of the cursor only while you type there",
            "Not while the keyboard is in another part of the window.",
        ),
        new(
            "editor.scrollbar.vertical",
            Kind::Choice(BARS),
            json!("auto"),
            "Bar for scrolling up and down",
            "The mouse wheel works without it too.",
        )
        .other_words("scrollbar"),
        new(
            "editor.scrollbar.horizontal",
            Kind::Choice(BARS),
            json!("auto"),
            "Bar for scrolling sideways",
            "Shift and the mouse wheel work without it too.",
        )
        .other_words("scrollbar"),
        new(
            "editor.acceptSuggestionOnEnter",
            Kind::Choice(&[("on", "On"), ("off", "Off")]),
            json!("on"),
            "Enter takes a suggestion",
            "Off, Enter makes a new line, and Tab takes what is chosen in the list.",
        )
        .other_words("accept completion"),
    ]
}

/// How a text in this language looks, by its name in the settings.
pub fn look(settings: &Settings, language: Option<&str>) -> Result<Options, String> {
    let text = |key| settings.get::<String>(key, language);
    let on = |key| settings.get::<bool>(key, language);
    let number = |key| settings.get::<f32>(key, language);
    let caret = |key| {
        Ok::<_, String>(match text(key)?.as_str() {
            "line-thin" => CaretShape::ThinBar,
            "block" => CaretShape::Block,
            "block-outline" => CaretShape::Frame,
            "underline" => CaretShape::Under,
            "underline-thin" => CaretShape::ThinUnder,
            _ => CaretShape::Bar,
        })
    };
    let column = settings.get("editor.wordWrapColumn", language)?;
    Ok(Options {
        size: number("editor.fontSize")?,
        bold: text("editor.fontWeight")? == "bold",
        line_height: number("editor.lineHeight")?,
        numbers: match text("editor.lineNumbers")?.as_str() {
            "off" => Numbers::Off,
            "relative" => Numbers::Relative,
            "interval" => Numbers::Tenth,
            _ => Numbers::On,
        },
        folds: on("editor.folding")?,
        current_line: match text("editor.renderLineHighlight")?.as_str() {
            "none" => CurrentLine::None,
            "gutter" => CurrentLine::Margin,
            "all" => CurrentLine::All,
            _ => CurrentLine::Text,
        },
        rulers: settings.get("editor.rulers", language)?,
        blanks: match text("editor.renderWhitespace")?.as_str() {
            "none" => Blanks::None,
            "boundary" => Blanks::Boundary,
            "trailing" => Blanks::Trailing,
            "all" => Blanks::All,
            _ => Blanks::Selection,
        },
        guides: on("editor.guides.indentation")?,
        active_guide: on("editor.guides.highlightActiveIndentation")?,
        wrap: match text("editor.wordWrap")?.as_str() {
            "on" => Wrap::Window,
            "wordWrapColumn" => Wrap::Column(column),
            "bounded" => Wrap::Bounded(column),
            _ => Wrap::Off,
        },
        beyond_last: on("editor.scrollBeyondLastLine")?,
        pairs: match text("editor.matchBrackets")?.as_str() {
            "never" => Pairs::Never,
            "near" => Pairs::Near,
            _ => Pairs::Always,
        },
        bracket_colors: on("editor.bracketPairColorization.enabled")?,
        same_words: text("editor.occurrencesHighlight")? != "off",
        drag_text: on("editor.dragAndDrop")?,
        caret: caret("editor.cursorStyle")?,
        overtype_caret: caret("editor.overtypeCursorStyle")?,
        caret_width: number("editor.cursorWidth")?,
        blinks: text("editor.cursorBlinking")? != "solid",
        wheel: number("editor.mouseWheelScrollSensitivity")?,
        wheel_zoom: on("editor.mouseWheelZoom")?,
        fast_wheel: number("editor.fastScrollSensitivity")?,
        explains: text("editor.hover.enabled")? != "off",
        rest: Duration::from_millis(settings.get("editor.hover.delay", language)?),
        ctrl_adds: text("editor.multiCursorModifier")? == "ctrlCmd",
        copies_line: on("editor.emptySelectionClipboard")?,
        has_menu: on("editor.contextmenu")?,
        around_caret: settings.get("editor.cursorSurroundingLines", language)?,
        selects_block: on("editor.columnSelection")?,
        line_when_focused: on("editor.renderLineHighlightOnlyWhenFocus")?,
        bars: [text("editor.scrollbar.vertical")? != "hidden", text("editor.scrollbar.horizontal")? != "hidden"],
        enter_accepts: text("editor.acceptSuggestionOnEnter")? != "off",
    })
}
