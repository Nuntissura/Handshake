//! From lines to the nodes of Kumihimo.

use std::collections::HashSet;
use std::ops::Range;
use std::path::Path;

use handshake_app_state_problems::Weight;
use handshake_code_editor_explorer::{Choices, Explorer, Kind, Mark, Marks, Row};
use kumihimo_ui::design::{Design, MetricToken as M};
use kumihimo_ui::display::IconId;
use kumihimo_ui::geom::Rect;
use kumihimo_ui::icons;
use kumihimo_ui::semantic::fnv64;
use kumihimo_ui::tokens::{ColorToken, StyleKind, TextToken};
use kumihimo_ui::tree::{Action, Align, Builder, Node, Paint, Role, Size};

use crate::around::Around;
use crate::field::Field;
use crate::lines::Line;

const INDENT: f32 = 12.0;
const CHEVRON: f32 = 16.0;
const ICON: f32 = 12.0;

pub(crate) fn row_height(design: &Design) -> f32 {
    design.metric(M::SizeMenuItemH)
}

/// What one drawing shows.
pub(crate) struct Shown<'a> {
    pub explorer: &'a Explorer,
    /// The rows of the lines in view.
    pub rows: &'a [(usize, Row)],
    pub around: &'a Around,
    pub marks: &'a Marks,
    pub lines: &'a [Line],
    /// The lines in view, and how far the first one is above the top.
    pub view: Range<usize>,
    pub above: f32,
    pub width: f32,
    pub open_shown: bool,
    /// The line that the keys are at, while the part has the keyboard.
    pub key_at: Option<usize>,
    /// The field for a name, and the line that it is on.
    pub name: Option<(usize, &'a Field)>,
    /// The folder that dragged files would go into.
    pub drop_into: Option<&'a Path>,
}

/// Where the name begins on a line.
fn name_x(depth: usize, folder: bool) -> f32 {
    4.0 + depth as f32 * INDENT + CHEVRON + if folder { CHEVRON + 2.0 } else { 0.0 }
}

/// Where the field for a name stands on a line of this size.
pub(crate) fn name_area(depth: usize, folder: bool, width: f32, height: f32) -> Rect {
    let x = name_x(depth, folder) - 4.0;
    Rect::xywh(x, 0.0, (width - x - 4.0).max(1.0), height)
}

/// Draws the lines in view. `ids` gets the id of every line that can be pressed.
pub(crate) fn lines(b: &mut Builder<'_>, shown: &Shown<'_>, ids: &mut Vec<(String, Line)>) {
    let height = row_height(b.design());
    let mut used = HashSet::new();
    for (place, at) in shown.view.clone().enumerate() {
        let line = shown.lines[at];
        let area = Rect::xywh(0.0, place as f32 * height - shown.above, shown.width, height);
        let around = shown.around;
        let field = shown.name.filter(|(line, _)| *line == at).map(|(_, field)| field);
        let mut look = Look { area, choices: shown.explorer.choices(), field, key_at: shown.key_at == Some(at), ..Look::default() };
        let id = match line {
            Line::OpenHead => {
                look.name = "Open Editors".to_owned();
                look.open = Some(shown.open_shown);
                look.strong = true;
                "explorer.open-editors".to_owned()
            }
            Line::FoldersHead => {
                look.name = "Folders".to_owned();
                look.strong = true;
                look.fixed = true;
                "explorer.folders".to_owned()
            }
            Line::Open(file) => {
                let file = &around.open[file];
                look.name.clone_from(&file.name);
                look.depth = 1;
                look.selected = around.front == Some(file.id);
                look.mark = file.path.as_ref().and_then(|path| shown.marks.of(path)).cloned().unwrap_or_default();
                (look.mark.is_open, look.mark.unsaved) = (false, file.unsaved);
                // A text without a file has only its name, which is its own.
                let key = file.path.as_ref().map_or(file.name.as_str().into(), |path| path.to_string_lossy());
                format!("explorer.open-{:x}", fnv64(&key))
            }
            Line::Row(number) => {
                let Some((_, row)) = shown.rows.iter().find(|(own, _)| *own == number) else { continue };
                look.name.clone_from(&row.name);
                look.depth = row.depth;
                look.pale = row.ignored || shown.explorer.is_cut(&row.path);
                look.selected = shown.explorer.is_picked(&row.path);
                look.open = match row.kind {
                    Kind::Root { open } | Kind::Folder { open } => Some(open),
                    Kind::File { nested } => nested,
                    Kind::Note => None,
                };
                look.folder = matches!(row.kind, Kind::Root { .. } | Kind::Folder { .. });
                look.strong = matches!(row.kind, Kind::Root { .. });
                look.drop_into = look.folder && shown.drop_into == Some(row.path.as_path());
                look.mark = shown.marks.of(&row.path).cloned().unwrap_or_default();
                if row.kind == Kind::Note {
                    (look.pale, look.fixed, look.selected, look.mark) = (true, true, false, Mark::default());
                }
                row_id(row)
            }
            Line::New { depth, folder } => {
                look.name = if folder { "New folder".to_owned() } else { "New file".to_owned() };
                (look.depth, look.folder, look.fixed) = (depth, folder, true);
                "explorer.new".to_owned()
            }
            Line::NoFolder => {
                look.name = "No folder is open.".to_owned();
                (look.pale, look.fixed) = (true, true);
                "explorer.no-folder".to_owned()
            }
            Line::NothingFound => {
                look.name = "No file has such a name.".to_owned();
                (look.pale, look.fixed) = (true, true);
                "explorer.nothing-found".to_owned()
            }
            Line::ChooseFolder => {
                look.name = "Open Folder…".to_owned();
                look.folder = true;
                "explorer.choose-folder".to_owned()
            }
            Line::Recent(folder) => {
                let path = &around.recent_folders[folder];
                look.name = path.to_string_lossy().into_owned();
                look.folder = true;
                format!("explorer.recent-{:x}", fnv64(&look.name))
            }
        };
        // A file that is nested under two others stands there twice.
        let id = if used.insert(id.clone()) { id } else { format!("{id}-line-{at}") };
        look.draw(b, &id);
        if !look.fixed {
            ids.push((id, line));
        }
    }
}

pub(crate) fn row_id(row: &Row) -> String {
    let what = if row.kind == Kind::Note { "note" } else { "row" };
    format!("explorer.{what}-{:x}", fnv64(&row.path.to_string_lossy()))
}

#[derive(Default)]
struct Look<'a> {
    area: Rect,
    choices: Choices,
    name: String,
    depth: usize,
    /// For a line that opens and closes.
    open: Option<bool>,
    folder: bool,
    strong: bool,
    pale: bool,
    selected: bool,
    /// Nothing happens when it is pressed.
    fixed: bool,
    key_at: bool,
    drop_into: bool,
    mark: Mark,
    /// Instead of the name.
    field: Option<&'a Field>,
}

impl Look<'_> {
    fn color(&self) -> ColorToken {
        if !self.choices.colors {
            return if self.pale { ColorToken::TextDisabled } else { ColorToken::TextPrimary };
        }
        match (self.mark.problem, self.mark.git) {
            (Some(Weight::Error), _) => ColorToken::StatusError,
            (Some(Weight::Warning), _) => ColorToken::StatusWarning,
            (_, Some("in conflict" | "contains conflicts" | "deleted")) => ColorToken::StatusError,
            (_, Some("new" | "added")) => ColorToken::StatusSuccess,
            (_, Some(_)) => ColorToken::StatusInfo,
            _ if self.pale => ColorToken::TextDisabled,
            _ => ColorToken::TextPrimary,
        }
    }

    /// What a screen reader says after the name.
    fn value(&self) -> String {
        let mark = &self.mark;
        let problems = match mark.problems {
            0 => None,
            1 => Some("1 problem".to_owned()),
            many => Some(format!("{many} problems")),
        };
        let word = |on: bool, word: &str| on.then(|| word.to_owned());
        let parts = [mark.git.map(str::to_owned), problems, word(mark.is_open, "open"), word(mark.unsaved, "not saved")];
        parts.into_iter().flatten().collect::<Vec<_>>().join(", ")
    }

    fn draw(&self, b: &mut Builder<'_>, id: &str) {
        let (width, height) = (self.area.w(), self.area.h());
        let mut actions = Vec::new();
        if !self.fixed {
            actions.extend([Action::Click, Action::Focus]);
            actions.extend(self.open.map(|open| if open { Action::Collapse } else { Action::Expand }));
        }
        let role = if self.fixed { Role::Label } else { Role::TreeItem };
        let mut node = Node::new(id, role).label(self.name.as_str()).actions(&actions).at(self.area);
        let value = self.value();
        if !value.is_empty() {
            node = node.value(value);
        }
        if !self.fixed {
            node = node.paint(Paint::Surface { kind: StyleKind::Row, radius: 0.0 });
        }
        b.begin(node.flags(|flags| (flags.clip, flags.selected) = (true, self.selected)));
        let mut x = 4.0 + self.depth as f32 * INDENT;
        if let Some(open) = self.open {
            icon(b, if open { "chev_down" } else { "chev_right" }, x, height);
        }
        x += CHEVRON;
        if self.folder {
            icon(b, "folder", x, height);
            x = name_x(self.depth, true);
        }
        if let Some(field) = self.field {
            field.draw(b, name_area(self.depth, self.folder, width, height), true);
            return b.end();
        }
        // At the right: the letter of Git or a dot for a folder, the number of problems, and a dot for unsaved text.
        let mut marks = Vec::new();
        marks.extend(self.mark.unsaved.then(|| "●".to_owned()));
        if self.choices.letters {
            marks.extend((self.mark.problems > 0 && !self.folder).then(|| self.mark.problems.min(99).to_string()));
            marks.extend(self.mark.letter.map(str::to_owned));
            if marks.is_empty() && self.folder && (self.mark.git.is_some() || self.mark.problem.is_some()) {
                marks.push("•".to_owned());
            }
        }
        let right = if marks.is_empty() { 4.0 } else { 8.0 + marks.len() as f32 * 16.0 };
        let token = if self.strong || self.mark.is_open { TextToken::BodyStrong } else { TextToken::Body };
        let color = self.color();
        words(b, &self.name, token, color, Align::Start, Rect::xywh(x, 0.0, (width - x - right).max(0.0), height));
        if !marks.is_empty() {
            let area = Rect::xywh(width - right, 0.0, right - 6.0, height);
            words(b, &marks.join(" "), TextToken::Caption, color, Align::End, area);
        }
        if self.key_at || self.drop_into {
            let paint = Paint::Round { fill: None, radius: 0.0, border: Some(ColorToken::FocusRing) };
            b.leaf(Node::deco().paint(paint).at(Rect::xywh(0.0, 0.0, width, height)));
        }
        b.end();
    }
}

fn icon(b: &mut Builder<'_>, name: &str, x: f32, height: f32) {
    let Some(icon): Option<IconId> = icons::ui(name) else { return };
    let paint = Paint::TintedIcon { icon, size: ICON, color: ColorToken::TextSecondary };
    b.leaf(Node::deco().paint(paint).at(Rect::xywh(x, (height - ICON) / 2.0, ICON, ICON)));
}

pub(crate) fn words(b: &mut Builder<'_>, text: &str, token: TextToken, color: ColorToken, align: Align, area: Rect) {
    let paint = Paint::Label { text: text.to_owned(), token, weight: 0, color: Some(color), align, ellipsis: true };
    b.leaf(Node::deco().paint(paint).size(Size::Fill, Size::Fill).at(area));
}
