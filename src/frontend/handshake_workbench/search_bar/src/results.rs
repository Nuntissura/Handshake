//! The results of one search in the Handpick core.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use handpick::{
    Action, ActionId, ActionKind, ByteSpan, Channel, ContextId, DeliveryStatus, Limits, Picker, PickerCoverage, PickerItem,
    ProviderId, ResultCategory, ResultId, ResultKey, SearchItem, Session, MAX_ID_BYTES,
};
use handshake_search_source::{Found, Item, Look, Row};

/// As many as Handpick takes.
const MOST: usize = 1024;
const MOST_MARKS: usize = 64;

/// So many of each list come first when more than one has results; the others follow.
const FIRST: usize = 6;

/// Which list a result is of, and what its source calls it.
#[derive(Clone)]
pub(crate) struct Chosen {
    pub list: String,
    pub key: String,
}

pub(crate) struct Results {
    session: Session,
    picker: Picker,
    /// What is in the picker, in the order in which it is shown.
    items: Vec<(ResultKey, Chosen)>,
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

    /// Puts in what the sources found for the text that stands there now, each with its list. Gives the status of all of
    /// them together, and the first result.
    pub fn take(&mut self, found: Vec<(String, Found)>, keep_choice: bool) -> Result<(DeliveryStatus, Option<SearchItem>), String> {
        let first = if found.len() > 1 { FIRST } else { MOST };
        let mut seen = HashSet::new();
        let (mut top, mut rest) = (Vec::new(), Vec::new());
        let mut coverage: Vec<PickerCoverage> = Vec::new();
        let (mut all, mut many) = (DeliveryStatus::Complete, 0);
        for (list, Found { items, category, status, .. }) in found {
            let provider = ProviderId::new(list.as_str())?;
            if all == DeliveryStatus::Complete && status != DeliveryStatus::StaleIndex {
                all = status;
            }
            let mut loaded = 0;
            for (at, Item { key, row }) in items.into_iter().enumerate() {
                let result = ResultKey { provider: provider.clone(), result: ResultId::new(short(&key))? };
                if !seen.insert((list.clone(), result.result.clone())) {
                    continue;
                }
                many += 1;
                if many > MOST {
                    continue;
                }
                loaded += 1;
                let shown = (item(result, &row, category)?, Chosen { list: list.clone(), key }, row);
                if at < first { top.push(shown) } else { rest.push(shown) }
            }
            match coverage.iter_mut().find(|known| known.category == category) {
                Some(known) => {
                    known.loaded += loaded;
                    if known.status == DeliveryStatus::Complete {
                        known.status = status;
                    }
                }
                None => coverage.push(PickerCoverage { category, status, loaded, total: None }),
            }
        }
        self.are_cut = many > MOST;
        for known in &mut coverage {
            known.total = (known.status == DeliveryStatus::Complete && !self.are_cut).then_some(known.loaded);
        }
        let (mut shown, mut items, mut rows) = (Vec::new(), Vec::new(), Vec::new());
        for (item, chosen, row) in top.into_iter().chain(rest) {
            items.push((item.item.key.clone(), chosen));
            shown.push(item);
            rows.push(row);
        }
        let plain: Vec<SearchItem> = shown.iter().map(|shown| shown.item.clone()).collect();
        let first = plain.first().cloned();
        let fence = self.session.begin().map_err(told)?;
        self.session.deliver(&fence, Channel::Search, all, plain).map_err(told)?;
        self.picker.set_results(shown, coverage).map_err(told)?;
        (self.items, self.rows) = (items, Rc::new(rows));
        if !keep_choice {
            self.choose(0)?;
        }
        Ok((all, first))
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

    pub fn at(&self, row: usize) -> Option<Chosen> {
        self.items.get(row).map(|(_, chosen)| chosen.clone())
    }

    /// Puts this text in the place of everything that is typed.
    pub fn complete(&mut self, text: &str) -> Result<(), String> {
        let span = ByteSpan { start: 0, end: self.session.draft().len() };
        let edit = handpick::CompletionEdit { fence: self.session.fence(), span, replacement: text.to_owned() };
        self.session.complete(edit).map(drop).map_err(told)
    }
}
