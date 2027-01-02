//! The results of one search in the Handpick core.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use handpick::{
    Action, ActionId, ActionKind, ByteSpan, Channel, ContextId, DeliveryStatus, Limits, Picker, PickerCoverage, PickerItem,
    ProviderId, ResultCategory, ResultId, ResultKey, SearchItem, Session, MAX_ID_BYTES,
};
use handshake_page_view::{Look, Row};

use crate::source::{Found, Item};

/// As many as Handpick takes.
const MOST: usize = 1024;
const MOST_MARKS: usize = 64;

pub(crate) struct Results {
    session: Session,
    picker: Picker,
    /// What is in the picker, in the order of the source.
    items: Vec<(ResultKey, String)>,
    pub rows: Rc<Vec<Row>>,
    /// More was found than Handpick holds.
    pub are_cut: bool,
}

/// Handpick takes names of at most 256 bytes; a path can be longer.
fn short(key: &str) -> String {
    if key.len() <= MAX_ID_BYTES {
        return key.to_owned();
    }
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    let (hash, mut from) = (format!("{:016x}", hasher.finish()), key.len() - 200);
    while !key.is_char_boundary(from) {
        from += 1;
    }
    hash + &key[from..]
}

fn told(problem: impl std::fmt::Display) -> String {
    format!("The search bar cannot show this: {problem}")
}

fn item(key: ResultKey, row: &Row, category: ResultCategory) -> Result<PickerItem, String> {
    let (mut label, mut highlights) = (String::new(), Vec::new());
    for words in &row.words {
        let start = label.len();
        label.push_str(&words.text);
        if words.look == Look::Found && !words.text.is_empty() && highlights.len() < MOST_MARKS {
            highlights.push(ByteSpan { start, end: label.len() });
        }
    }
    let kind = if category == ResultCategory::Actions { ActionKind::RunCommand } else { ActionKind::Open };
    let actions = vec![Action { id: ActionId::new("open")?, kind }];
    let item = SearchItem { key, label, detail: None, actions };
    Ok(PickerItem { item, category, location: None, highlights, preview: None })
}

impl Results {
    pub fn new() -> Result<Self, String> {
        let limits = Limits {
            max_text_bytes: 65_536,
            max_pins: 0,
            max_items: MOST,
            max_item_bytes: 65_536,
            max_actions_per_item: 1,
        };
        let mut picker = Picker::new();
        // The list scrolls, so every result of a group is shown. This is quick only while the picker is empty.
        for category in ResultCategory::ALL {
            for _ in 0..MOST.div_ceil(3) {
                picker.show_more(category);
            }
        }
        let session = Session::new(ContextId::new("window")?, limits);
        Ok(Self { session, picker, items: Vec::new(), rows: Rc::default(), are_cut: false })
    }

    pub fn typed(&self) -> &str {
        self.session.draft()
    }

    pub fn set_typed(&mut self, text: String) -> Result<(), String> {
        self.session.set_draft(text).map_err(told)
    }

    /// Puts in what a source found for the text that stands there now.
    pub fn take(&mut self, source: &str, found: Found, keep_choice: bool) -> Result<(), String> {
        let Found { items, category, status, .. } = found;
        let provider = ProviderId::new(source)?;
        let mut seen = HashSet::new();
        let (mut keys, mut rows, mut shown) = (Vec::new(), Vec::new(), Vec::new());
        self.are_cut = items.len() > MOST;
        for Item { key, row } in items.into_iter().take(MOST) {
            let result = ResultKey { provider: provider.clone(), result: ResultId::new(short(&key))? };
            if seen.insert(result.result.clone()) {
                shown.push(item(result.clone(), &row, category)?);
                keys.push((result, key));
                rows.push(row);
            }
        }
        let fence = self.session.begin().map_err(told)?;
        let plain = shown.iter().map(|shown| shown.item.clone()).collect();
        self.session.deliver(&fence, Channel::Search, status, plain).map_err(told)?;
        let loaded = u32::try_from(shown.len()).map_err(told)?;
        let total = (status == DeliveryStatus::Complete && !self.are_cut).then_some(loaded);
        self.picker.set_results(shown, vec![PickerCoverage { category, status, loaded, total }]).map_err(told)?;
        (self.items, self.rows) = (keys, Rc::new(rows));
        if !keep_choice {
            self.choose(0)?;
        }
        Ok(())
    }

    pub fn choose(&mut self, row: usize) -> Result<(), String> {
        let Some((key, _)) = self.items.get(row) else { return Ok(()) };
        self.picker.select(key.clone()).map_err(told)?;
        self.session.select(key.clone()).map_err(told)
    }

    /// The row that is chosen now.
    pub fn chosen(&self) -> Option<usize> {
        let chosen = self.picker.view().selected?;
        self.items.iter().position(|(key, _)| *key == chosen)
    }

    /// What the source calls this row.
    pub fn key(&self, row: usize) -> Option<&str> {
        self.items.get(row).map(|(_, key)| key.as_str())
    }

    /// Puts this text in the place of everything that is typed.
    pub fn complete(&mut self, text: &str) -> Result<(), String> {
        let span = ByteSpan { start: 0, end: self.session.draft().len() };
        let edit = handpick::CompletionEdit { fence: self.session.fence(), span, replacement: text.to_owned() };
        self.session.complete(edit).map(drop).map_err(told)
    }
}
