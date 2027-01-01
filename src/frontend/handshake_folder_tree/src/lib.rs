use egui::Color32;

pub const MAX_BUILD_DEPTH: usize = 20;

const CSS_BASIC_NAMED_COLORS: [(&str, &str); 18] = [
    ("black", "000000"),
    ("silver", "c0c0c0"),
    ("gray", "808080"),
    ("grey", "808080"),
    ("white", "ffffff"),
    ("maroon", "800000"),
    ("red", "ff0000"),
    ("purple", "800080"),
    ("fuchsia", "ff00ff"),
    ("green", "008000"),
    ("lime", "00ff00"),
    ("olive", "808000"),
    ("yellow", "ffff00"),
    ("navy", "000080"),
    ("blue", "0000ff"),
    ("teal", "008080"),
    ("aqua", "00ffff"),
    ("cyan", "00ffff"),
];

pub fn parse_folder_color_token(token: &str) -> Option<Color32> {
    let named_hex = CSS_BASIC_NAMED_COLORS
        .iter()
        .find(|(name, _)| token.eq_ignore_ascii_case(name))
        .map(|(_, hex)| *hex);
    let s = named_hex.unwrap_or_else(|| token.strip_prefix('#').unwrap_or(token));
    if !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let expanded;
    let s = if s.len() == 3 {
        expanded = s
            .chars()
            .flat_map(|component| [component, component])
            .collect::<String>();
        expanded.as_str()
    } else if s.len() == 6 {
        s
    } else {
        return None;
    };
    let r = u8::from_str_radix(&s[0..2], 16).ok()?;
    let g = u8::from_str_radix(&s[2..4], 16).ok()?;
    let b = u8::from_str_radix(&s[4..6], 16).ok()?;
    Some(Color32::from_rgba_unmultiplied(r, g, b, 255))
}

pub fn parse_hex_color(token: &str) -> Option<Color32> {
    parse_folder_color_token(token)
}

pub fn color_to_hex(color: Color32) -> String {
    format!("#{:02x}{:02x}{:02x}", color.r(), color.g(), color.b())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderOpenCompletion {
    Ready,
    Pending,
    Applied,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderRow {
    pub folder_id: String,
    pub parent_folder_id: Option<String>,
    pub name: String,
    pub color: Option<String>,
}

impl FolderRow {
    pub fn new(
        folder_id: impl Into<String>,
        parent_folder_id: Option<String>,
        name: impl Into<String>,
        color: Option<String>,
    ) -> Self {
        Self {
            folder_id: folder_id.into(),
            parent_folder_id,
            name: name.into(),
            color,
        }
    }
}

pub fn content_icon(content_type: &str) -> char {
    match content_type {
        "note" => '📝',
        "file" | "annotated_file" => '📄',
        "tag_hub" => '#',
        "journal" => '📔',
        "canvas" => '🎨',
        "view_def" => '▦',
        _ => '•',
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeafBlock {
    pub block_id: String,
    pub title: String,
    pub content_type: String,
}

impl LeafBlock {
    pub fn new(
        block_id: impl Into<String>,
        title: impl Into<String>,
        content_type: impl Into<String>,
    ) -> Self {
        Self {
            block_id: block_id.into(),
            title: title.into(),
            content_type: content_type.into(),
        }
    }

    pub fn icon(&self) -> char {
        content_icon(&self.content_type)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderNode {
    pub folder_id: String,
    pub title: String,
    pub color: Option<Color32>,
    pub child_folders: Vec<FolderNode>,
    pub child_blocks: Option<Vec<LeafBlock>>,
    pub expanded: bool,
    pub loading: bool,
    pub child_error: Option<String>,
    expansion_generation: u64,
    expansion_action_generation: Option<u64>,
    child_request_sequence: Option<u64>,
    expansion_request_sequence: Option<u64>,
    expansion_terminal_sequence: Option<u64>,
    reveal_children_once: bool,
}

impl FolderNode {
    fn new(row: &FolderRow) -> Self {
        Self {
            folder_id: row.folder_id.clone(),
            title: if row.name.trim().is_empty() {
                row.folder_id.clone()
            } else {
                row.name.clone()
            },
            color: row.color.as_deref().and_then(parse_hex_color),
            child_folders: Vec::new(),
            child_blocks: None,
            expanded: false,
            loading: false,
            child_error: None,
            expansion_generation: 0,
            expansion_action_generation: None,
            child_request_sequence: None,
            expansion_request_sequence: None,
            expansion_terminal_sequence: None,
            reveal_children_once: false,
        }
    }

    pub fn begin_open_action(&mut self) -> u64 {
        self.expansion_generation = self
            .expansion_generation
            .checked_add(1)
            .expect("folder expansion generation exhausted");
        self.expansion_action_generation = Some(self.expansion_generation);
        self.child_request_sequence = None;
        self.expansion_request_sequence = None;
        self.expansion_terminal_sequence = None;
        self.reveal_children_once = false;
        self.expanded = true;
        self.child_error = None;
        self.expansion_generation
    }

    pub fn bind_open_request(&mut self, action_generation: u64, request_sequence: u64) -> bool {
        if self.expansion_action_generation != Some(action_generation)
            || self.expansion_generation != action_generation
        {
            return false;
        }
        self.child_request_sequence = Some(request_sequence);
        self.expansion_request_sequence = Some(request_sequence);
        self.expansion_terminal_sequence = None;
        self.reveal_children_once = false;
        self.expanded = true;
        self.loading = true;
        self.child_error = None;
        true
    }

    pub fn bind_disclosure_request(&mut self, request_sequence: u64) {
        self.child_request_sequence = Some(request_sequence);
        self.reveal_children_once = false;
        self.loading = true;
        self.child_error = None;
    }

    pub fn complete_child_request(&mut self, request_sequence: u64) -> bool {
        if self.child_request_sequence != Some(request_sequence) {
            return false;
        }
        self.child_request_sequence = None;
        if self.expansion_request_sequence == Some(request_sequence) {
            self.expansion_terminal_sequence = Some(request_sequence);
        }
        self.loading = false;
        true
    }

    pub fn reveal_loaded_children_once(&mut self) {
        self.reveal_children_once = self.expanded && self.child_blocks.is_some();
    }

    pub fn collapse(&mut self) {
        self.expanded = false;
        self.reveal_children_once = false;
    }

    pub fn expansion_completion_state(&self, selected: bool) -> FolderOpenCompletion {
        if self.expansion_action_generation != Some(self.expansion_generation) {
            return FolderOpenCompletion::Ready;
        }
        let exact_request_terminal = self.expansion_request_sequence.is_some()
            && self.expansion_terminal_sequence == self.expansion_request_sequence;
        if selected
            && self.expanded
            && !self.loading
            && exact_request_terminal
            && (self.child_blocks.is_some() || self.child_error.is_some())
        {
            FolderOpenCompletion::Applied
        } else {
            FolderOpenCompletion::Pending
        }
    }

    pub fn expansion_generation(&self) -> u64 {
        self.expansion_generation
    }

    pub fn expansion_request_sequence(&self) -> Option<u64> {
        self.expansion_request_sequence
    }

    pub fn expansion_terminal_sequence(&self) -> Option<u64> {
        self.expansion_terminal_sequence
    }

    pub fn take_reveal_children_once(&mut self) -> bool {
        std::mem::take(&mut self.reveal_children_once)
    }

    pub fn folder_count(&self) -> usize {
        1 + self
            .child_folders
            .iter()
            .map(FolderNode::folder_count)
            .sum::<usize>()
    }

    pub fn find_mut(&mut self, folder_id: &str) -> Option<&mut FolderNode> {
        if self.folder_id == folder_id {
            return Some(self);
        }
        for c in &mut self.child_folders {
            if let Some(found) = c.find_mut(folder_id) {
                return Some(found);
            }
        }
        None
    }

    pub fn first_child_error(&self) -> Option<&str> {
        self.child_error.as_deref().or_else(|| {
            self.child_folders
                .iter()
                .find_map(FolderNode::first_child_error)
        })
    }
}

pub fn build_tree(rows: &[FolderRow]) -> Vec<FolderNode> {
    use std::collections::{HashMap, HashSet};

    // Index rows by id and map parent -> ordered children ids.
    let id_set: HashSet<&str> = rows.iter().map(|r| r.folder_id.as_str()).collect();
    let by_id: HashMap<&str, &FolderRow> = rows.iter().map(|r| (r.folder_id.as_str(), r)).collect();
    let mut children_of: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut roots: Vec<&str> = Vec::new();
    for r in rows {
        match &r.parent_folder_id {
            Some(p) if id_set.contains(p.as_str()) => {
                children_of
                    .entry(p.as_str())
                    .or_default()
                    .push(r.folder_id.as_str());
            }
            // No parent, or a parent id that isn't in the set (orphan) => a root.
            _ => roots.push(r.folder_id.as_str()),
        }
    }

    fn build_node<'a>(
        id: &'a str,
        by_id: &HashMap<&'a str, &'a FolderRow>,
        children_of: &HashMap<&'a str, Vec<&'a str>>,
        visited: &mut std::collections::HashSet<&'a str>,
        depth: usize,
    ) -> Option<FolderNode> {
        // Cycle guard (RISK-1): a folder already on the current path is not re-entered. Depth guard
        // (MC-1): stop recursing past the build cap so a pathological chain terminates.
        if depth >= MAX_BUILD_DEPTH || !visited.insert(id) {
            return None;
        }
        let row = by_id.get(id)?;
        let mut node = FolderNode::new(row);
        if let Some(kids) = children_of.get(id) {
            for kid in kids {
                if let Some(child) = build_node(kid, by_id, children_of, visited, depth + 1) {
                    node.child_folders.push(child);
                }
            }
        }
        visited.remove(id);
        Some(node)
    }

    let mut visited: HashSet<&str> = HashSet::new();
    roots
        .into_iter()
        .filter_map(|id| build_node(id, &by_id, &children_of, &mut visited, 0))
        .collect()
}
