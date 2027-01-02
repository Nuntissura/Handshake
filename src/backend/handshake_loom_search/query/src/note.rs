use std::ops::Range;
use std::sync::{Arc, OnceLock};

use handshake_note_parse::{Derived, Node, Seg, I, K};
use serde_json::Value as Json;

/// A note as the search needs it. Clones share the text.
#[derive(Clone)]
pub struct Note {
    /// `folder/title.md`.
    path: Arc<str>,
    title_at: usize,
    text: Arc<str>,
    /// Made when a query first asks for it; most ask only for words.
    structure: Arc<OnceLock<Structure>>,
}

#[derive(Default)]
pub(crate) struct Structure {
    /// Where each tag stands, without its sign.
    pub tags: Vec<(Range<usize>, String)>,
    pub properties: Vec<(Range<usize>, String, Json)>,
    pub blocks: Vec<Range<usize>>,
    /// From one heading to the next.
    pub sections: Vec<Range<usize>>,
    /// The words of each task, and whether it is done.
    pub tasks: Vec<(Range<usize>, bool)>,
}

impl Note {
    pub fn new(folder: &str, title: &str, text: impl Into<Arc<str>>) -> Self {
        let (path, title_at) = path(folder, title);
        Self { path, title_at, text: text.into(), structure: Arc::default() }
    }

    /// The same text under another name.
    pub fn renamed(&self, folder: &str, title: &str) -> Self {
        let (path, title_at) = path(folder, title);
        Self { path, title_at, ..self.clone() }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// `folder/title.md`.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Where the title begins in the path.
    pub fn title_at(&self) -> usize {
        self.title_at
    }

    pub(crate) fn structure(&self) -> &Structure {
        self.structure.get_or_init(|| Structure::of(&self.text))
    }
}

fn path(folder: &str, title: &str) -> (Arc<str>, usize) {
    let folder = folder.trim_matches('/');
    if folder.is_empty() {
        (format!("{title}.md").into(), 0)
    } else {
        (format!("{folder}/{title}.md").into(), folder.len() + 1)
    }
}

impl Structure {
    fn of(text: &str) -> Self {
        let mut all = Self::default();
        let (mut at, mut section) = (0, 0);
        for segment in &Derived::full(text).segs {
            let end = at + segment.len as usize;
            let first = segment.nodes.first().map(|node| node.k);
            if matches!(first, Some(K::Heading(_))) && at > section {
                all.sections.push(section..at);
                section = at;
            }
            if first == Some(K::Front) {
                all.take_properties(segment, text, at..end);
            } else {
                all.take_blocks(segment, text, at..end);
            }
            at = end;
        }
        if text.len() > section {
            all.sections.push(section..text.len());
        }
        all
    }

    fn take_properties(&mut self, segment: &Seg, text: &str, whole: Range<usize>) {
        for item in segment.items().iter().filter(|item| item.k == I::Prop) {
            let Ok(value) = serde_json::from_str::<Json>(&item.b) else {
                continue;
            };
            let place = line_of_property(&text[whole.clone()], &item.a);
            let place = place.start + whole.start..place.end + whole.start;
            if matches!(item.a.to_lowercase().as_str(), "tags" | "tag") {
                let tags: Vec<&str> = match &value {
                    Json::Array(all) => all.iter().filter_map(Json::as_str).collect(),
                    Json::String(all) => all.split([',', ' ']).collect(),
                    _ => Vec::new(),
                };
                let tags = tags.iter().map(|tag| tag.trim().trim_start_matches('#')).filter(|tag| !tag.is_empty());
                let places = tags.map(|tag| {
                    let found = text[place.end..whole.end].find(tag).map(|found| place.end + found);
                    (found.map_or(place.clone(), |found| found..found + tag.len()), tag.to_owned())
                });
                self.tags.extend(places);
            }
            self.properties.push((place, item.a.clone(), value));
        }
        self.blocks.push(whole);
    }

    fn take_blocks(&mut self, segment: &Seg, text: &str, whole: Range<usize>) {
        let moved = |start: u32, end: u32| whole.start + start as usize..whole.start + end as usize;
        for tag in segment.items().iter().filter(|item| item.k == I::Tag) {
            self.tags.push((moved(tag.start, tag.end), tag.a.trim_start_matches('#').to_owned()));
        }
        let mut tasks = segment.items().iter().filter(|item| item.k == I::Task).peekable();
        for (at, node) in segment.nodes.iter().enumerate().filter(|(_, node)| node.k == K::Item) {
            let own = own_end(&segment.nodes[at..]);
            let item = moved(node.start, own);
            while tasks.peek().is_some_and(|task| task.end <= node.start) {
                tasks.next();
            }
            // The place of the item leaves out the blanks before it, which that of the task has.
            let blank = |task: &&handshake_note_parse::Item| {
                let (from, to) = (moved(task.start, task.start).start, item.start);
                from <= to && text[from..to].trim().is_empty()
            };
            if let Some(task) = tasks.next_if(blank) {
                let words = text[item.clone()].find(']').map_or(item.start, |mark| item.start + mark + 1);
                self.tasks.push((words..item.end, task.a != " "));
            }
            self.blocks.push(item);
        }
        let is_list = matches!(segment.nodes.first().map(|node| node.k), Some(K::List(_)));
        if !is_list && !text[whole.clone()].trim().is_empty() {
            self.blocks.push(whole);
        }
    }
}

/// Where an item ends without the lists inside it.
fn own_end(nodes: &[Node]) -> u32 {
    let item = &nodes[0];
    let mut inside = nodes[1..].iter().take_while(|node| node.depth > item.depth);
    let list = inside.find(|node| matches!(node.k, K::List(_)));
    list.map_or(item.end, |list| list.start.clamp(item.start, item.end))
}

/// The name of a property in the block at the start; the whole first line when it is written in another way.
fn line_of_property(front: &str, name: &str) -> Range<usize> {
    let mut at = 0;
    for line in front.split_inclusive('\n') {
        let bare = line.trim_start_matches(['"', '\'']);
        if bare.strip_prefix(name).is_some_and(|after| after.trim_start_matches(['"', '\'', ' ']).starts_with(':')) {
            let start = at + line.len() - bare.len();
            return start..start + name.len();
        }
        at += line.len();
    }
    0..front.lines().next().map_or(0, str::len)
}
