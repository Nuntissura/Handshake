//! Which buttons there are, and the sign of each on a field of 16 by 16.

/// A line of a sign: x and y of its two ends.
pub(crate) type Stroke = [f32; 4];

pub(crate) enum Sign {
    Strokes(&'static [Stroke]),
    Letter(&'static str),
    /// Of the icons of Kumihimo.
    Icon(&'static str),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum What {
    Run(&'static str),
    Headings,
    Colours,
    Tag,
    File,
    /// The tools that do not fit.
    More,
}

pub(crate) struct Tool {
    pub id: &'static str,
    pub name: &'static str,
    pub what: What,
    pub sign: Sign,
    /// A line stands before it.
    pub begins: bool,
}

const fn tool(id: &'static str, name: &'static str, what: What, sign: Sign, begins: bool) -> Tool {
    Tool { id, name, what, sign, begins }
}

pub(crate) const TOOLS: [Tool; 14] = [
    tool("headings", "Heading", What::Headings, Sign::Strokes(HEADING), false),
    tool("bold", "Bold", What::Run("toggle_bold"), Sign::Letter("B"), true),
    tool("italic", "Italic", What::Run("toggle_italic"), Sign::Strokes(ITALIC), false),
    tool("highlight", "Highlight", What::Run("toggle_highlight"), Sign::Strokes(HIGHLIGHT), false),
    tool("colours", "Highlight colour", What::Colours, Sign::Strokes(DOWN), false),
    tool("bullets", "Bullet list", What::Run("toggle_bullet_list"), Sign::Strokes(BULLETS), true),
    tool("numbers", "Numbered list", What::Run("toggle_ordered_list"), Sign::Strokes(NUMBERS), false),
    tool("task", "Checklist", What::Run("toggle_task_list"), Sign::Strokes(TASK), false),
    tool("quote", "Quote", What::Run("set_blockquote"), Sign::Strokes(QUOTE), true),
    tool("code", "Inline code", What::Run("toggle_code"), Sign::Strokes(CODE), false),
    tool("code-block", "Code block", What::Run("set_code_block"), Sign::Strokes(CODE_BLOCK), false),
    tool("link", "Link", What::Run("insert_link"), Sign::Icon("link"), true),
    tool("tag", "Tag", What::Tag, Sign::Strokes(TAG), false),
    tool("file", "Add a file", What::File, Sign::Strokes(FILE), false),
];

pub(crate) const MORE: Tool = tool("more", "More tools", What::More, Sign::Icon("more"), true);

/// The entries of the menus: a command and its name.
pub(crate) const HEADINGS: [(&str, &str); 7] = [
    ("set_paragraph", "Paragraph"),
    ("set_heading_1", "Heading 1"),
    ("set_heading_2", "Heading 2"),
    ("set_heading_3", "Heading 3"),
    ("set_heading_4", "Heading 4"),
    ("set_heading_5", "Heading 5"),
    ("set_heading_6", "Heading 6"),
];
pub(crate) const COLOURS: [(&str, &str); 6] = [
    ("highlight_red", "Red"),
    ("highlight_orange", "Orange"),
    ("highlight_yellow", "Yellow"),
    ("highlight_green", "Green"),
    ("highlight_blue", "Blue"),
    ("highlight_purple", "Purple"),
];

const HEADING: &[Stroke] = &[[4.0, 3.0, 4.0, 13.0], [12.0, 3.0, 12.0, 13.0], [4.0, 8.0, 12.0, 8.0]];
const ITALIC: &[Stroke] = &[[7.0, 3.0, 12.0, 3.0], [4.0, 13.0, 9.0, 13.0], [9.5, 3.0, 6.5, 13.0]];
const HIGHLIGHT: &[Stroke] = &[
    [4.0, 9.0, 10.0, 3.0],
    [10.0, 3.0, 12.5, 5.5],
    [12.5, 5.5, 6.5, 11.5],
    [6.5, 11.5, 4.0, 9.0],
    [2.5, 14.0, 13.5, 14.0],
];
const DOWN: &[Stroke] = &[[5.0, 7.0, 8.0, 10.0], [8.0, 10.0, 11.0, 7.0]];
const BULLETS: &[Stroke] = &[
    [2.0, 4.0, 3.5, 4.0],
    [2.0, 8.0, 3.5, 8.0],
    [2.0, 12.0, 3.5, 12.0],
    [6.0, 4.0, 14.0, 4.0],
    [6.0, 8.0, 14.0, 8.0],
    [6.0, 12.0, 14.0, 12.0],
];
const NUMBERS: &[Stroke] = &[
    [3.0, 2.0, 3.0, 6.5],
    [1.8, 3.2, 3.0, 2.0],
    [1.8, 9.5, 4.0, 9.5],
    [4.0, 9.5, 1.8, 13.5],
    [1.8, 13.5, 4.2, 13.5],
    [7.0, 4.5, 14.0, 4.5],
    [7.0, 11.5, 14.0, 11.5],
];
const TASK: &[Stroke] = &[
    [3.0, 3.0, 13.0, 3.0],
    [13.0, 3.0, 13.0, 13.0],
    [13.0, 13.0, 3.0, 13.0],
    [3.0, 13.0, 3.0, 3.0],
    [5.5, 8.0, 7.5, 10.0],
    [7.5, 10.0, 11.0, 5.5],
];
const QUOTE: &[Stroke] =
    &[[3.0, 3.0, 3.0, 13.0], [6.0, 4.0, 13.5, 4.0], [6.0, 8.0, 13.5, 8.0], [6.0, 12.0, 10.5, 12.0]];
const CODE: &[Stroke] =
    &[[6.0, 4.0, 2.0, 8.0], [2.0, 8.0, 6.0, 12.0], [10.0, 4.0, 14.0, 8.0], [14.0, 8.0, 10.0, 12.0]];
const CODE_BLOCK: &[Stroke] = &[
    [2.0, 3.0, 14.0, 3.0],
    [14.0, 3.0, 14.0, 13.0],
    [14.0, 13.0, 2.0, 13.0],
    [2.0, 13.0, 2.0, 3.0],
    [4.5, 6.0, 6.5, 8.0],
    [6.5, 8.0, 4.5, 10.0],
    [8.0, 10.0, 11.0, 10.0],
];
const TAG: &[Stroke] =
    &[[6.5, 3.0, 5.0, 13.0], [11.0, 3.0, 9.5, 13.0], [3.0, 6.0, 13.5, 6.0], [2.5, 10.0, 13.0, 10.0]];
const FILE: &[Stroke] = &[
    [4.0, 2.0, 9.0, 2.0],
    [9.0, 2.0, 12.0, 5.0],
    [12.0, 5.0, 12.0, 14.0],
    [12.0, 14.0, 4.0, 14.0],
    [4.0, 14.0, 4.0, 2.0],
    [8.0, 7.0, 8.0, 11.5],
    [5.8, 9.2, 10.2, 9.2],
];
