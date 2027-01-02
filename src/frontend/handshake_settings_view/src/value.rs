//! A value of a setting as blocks of a page, by its [`Kind`], and a change of it back into the value.
//!
//! The id of a block is the id of the setting, then a dot and a number for every step into the value, then a dot and
//! what a button does: `settings.value.todo.tags.2.remove`.

use std::collections::BTreeMap;

use handshake_page_view::{Act, Area, Ask, Block, Button, Card, Choice, Field, Look, Words};
use handshake_settings_registry::{Fault, Kind, Step};
use serde_json::{json, Map, Value};

/// A value while it is changed.
#[derive(Clone, Default)]
pub(crate) struct Editing {
    /// What was typed and cannot be used yet.
    pub value: Option<Value>,
    /// Numbers as they were typed, such as "1." on the way to "1.5".
    texts: BTreeMap<String, String>,
    /// Which sort was chosen where more than one is possible.
    sorts: BTreeMap<String, usize>,
}

/// The first value of a kind, for something new.
fn start(kind: &Kind) -> Value {
    match kind {
        Kind::OnOff => json!(false),
        Kind::Whole { least, most } => json!(0.clamp(*least, *most)),
        Kind::Number { least, most } => json!(0.0_f64.clamp(*least, *most)),
        Kind::Text | Kind::TextThat(_) => json!(""),
        Kind::Choice(choices) => choices.first().map_or(Value::Null, |(name, _)| json!(name)),
        Kind::List(_) => json!([]),
        Kind::Table(_) | Kind::TableOf(..) => json!({}),
        Kind::Record(fields) => {
            let needed = fields.iter().filter(|field| field.required);
            Value::Object(needed.map(|field| (field.name.to_owned(), start(&field.kind))).collect())
        }
        Kind::Nothing => Value::Null,
        Kind::Either(kinds) => kinds.first().map_or(Value::Null, start),
        Kind::Private(kind) => start(kind),
    }
}

fn sort_name(kind: &Kind) -> &'static str {
    match kind {
        Kind::OnOff => "On or off",
        Kind::Whole { .. } | Kind::Number { .. } => "A number",
        Kind::Text | Kind::TextThat(_) => "A text",
        Kind::Choice(_) => "One of a list",
        Kind::List(_) => "A list",
        Kind::Table(_) | Kind::TableOf(..) => "A table",
        Kind::Record(_) => "Details",
        Kind::Nothing => "Nothing",
        Kind::Either(_) => "Something else",
        Kind::Private(kind) => sort_name(kind),
    }
}

fn step_words(path: &[Step]) -> String {
    let words = path.iter().map(|step| match step {
        Step::Name(name) => name.clone(),
        Step::At(at) => (at + 1).to_string(),
    });
    words.collect::<Vec<_>>().join(", ")
}

/// What is wrong, with the place in the value.
pub(crate) fn fault_words(fault: &Fault) -> String {
    if fault.path.is_empty() { fault.text.clone() } else { format!("{}: {}", step_words(&fault.path), fault.text) }
}

/// A value in a few words, for a line.
pub(crate) fn in_words(value: &Value) -> String {
    match value {
        Value::Null => "nothing".to_owned(),
        Value::Bool(on) => if *on { "on" } else { "off" }.to_owned(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn button(id: String, label: &str, name: String, ask: Option<Ask>) -> Button {
    Button { id, label: label.to_owned(), name, ask, disabled: None, on: None }
}

/// A place in the value while its blocks are made.
struct Spot<'a> {
    id: String,
    /// For a screen reader: the setting and the steps to here.
    name: String,
    private: bool,
    faults: &'a [Fault],
    path: Vec<Step>,
}

impl<'a> Spot<'a> {
    fn into(&self, at: usize, step: Step) -> Spot<'a> {
        let name = format!("{}, {}", self.name, step_words(std::slice::from_ref(&step)));
        let mut path = self.path.clone();
        path.push(step);
        Spot { id: format!("{}.{at}", self.id), name, private: self.private, faults: self.faults, path }
    }

    fn fault(&self) -> Option<String> {
        self.faults.iter().find(|fault| fault.path == self.path).map(|fault| fault.text.clone())
    }

    fn card(self, blocks: Vec<Block>) -> Block {
        Block::Card(Card { id: format!("{}.card", self.id), name: self.name, value: String::new(), blocks })
    }

    fn button(&self, what: &str, label: &str, ask: Option<Ask>) -> Button {
        button(format!("{}.{what}", self.id), label, format!("{label}: {}", self.name), ask)
    }
}

impl Editing {
    /// The sort that counts, where more than one is possible.
    fn sort(&self, id: &str, kinds: &[Kind], value: &Value) -> usize {
        let chosen = self.sorts.get(id).copied().filter(|at| *at < kinds.len());
        let good = || kinds.iter().position(|kind| kind.faults(value).is_empty());
        // Of the right sort, with a mistake inside.
        let near = || kinds.iter().position(|kind| kind.faults(value).iter().all(|fault| !fault.path.is_empty()));
        chosen.or_else(good).or_else(near).unwrap_or(0)
    }

    /// The blocks to change `value` with.
    pub fn blocks(&self, kind: &Kind, value: &Value, id: &str, name: &str) -> Vec<Block> {
        let faults = kind.faults(value);
        let spot = Spot { id: id.to_owned(), name: name.to_owned(), private: false, faults: &faults, path: Vec::new() };
        let mut blocks = Vec::new();
        self.add(kind, value, &spot, &mut blocks);
        blocks
    }

    fn add(&self, kind: &Kind, value: &Value, spot: &Spot<'_>, blocks: &mut Vec<Block>) {
        let (id, name) = (spot.id.clone(), spot.name.clone());
        match kind {
            Kind::OnOff => blocks.push(Block::Switch { id, name, on: value == &json!(true) }),
            Kind::Whole { .. } | Kind::Number { .. } => {
                let typed = self.texts.get(&id).filter(|text| number(kind, text) == *value).cloned();
                let value = typed.unwrap_or_else(|| in_words(value));
                blocks.push(Block::Field(Field { id, name, value, hint: kind.words(), error: spot.fault() }));
            }
            Kind::Text | Kind::TextThat(_) => {
                let value = value.as_str().unwrap_or_default().to_owned();
                blocks.push(if spot.private {
                    Block::Secret(Field { id, name, value, hint: String::new(), error: spot.fault() })
                } else if value.contains(['\n', '\r']) {
                    Block::Area(Area { id, name, value, shown: 4, ..Area::default() })
                } else {
                    Block::Field(Field { id, name, value, hint: String::new(), error: spot.fault() })
                });
            }
            Kind::Choice(choices) => {
                let words = |(name, meaning): &(&str, &str)| if meaning.is_empty() { *name } else { *meaning }.to_owned();
                let mut options: Vec<_> = choices.iter().map(words).collect();
                let chosen = choices.iter().position(|(name, _)| value == name).unwrap_or_else(|| {
                    options.push(in_words(value));
                    options.len() - 1
                });
                blocks.push(Block::Choice(Choice { id, name, options, chosen }));
            }
            Kind::List(kind) => {
                for (at, item) in value.as_array().into_iter().flatten().enumerate() {
                    let inner = spot.into(at, Step::At(at));
                    let mut inside = Vec::new();
                    self.add(kind, item, &inner, &mut inside);
                    let mut buttons = vec![inner.button("remove", "Remove", None)];
                    if at > 0 {
                        buttons.push(inner.button("up", "Move up", None));
                    }
                    inside.push(Block::Buttons(buttons));
                    blocks.push(inner.card(inside));
                }
                blocks.push(Block::Buttons(vec![spot.button("add", "Add", None)]));
            }
            Kind::Table(kind) | Kind::TableOf(_, kind) => {
                for (at, (key, item)) in value.as_object().into_iter().flatten().enumerate() {
                    let inner = spot.into(at, Step::Name(key.clone()));
                    let mut inside = vec![Block::Text(Words::new(key, Look::Strong))];
                    self.add(kind, item, &inner, &mut inside);
                    let ask = Ask::Text { question: "The new name:".to_owned(), hint: key.clone() };
                    let buttons = vec![inner.button("remove", "Remove", None), inner.button("rename", "Rename", Some(ask))];
                    inside.push(Block::Buttons(buttons));
                    blocks.push(inner.card(inside));
                }
                let ask = Ask::Text { question: format!("{name}: the name of the new one:"), hint: String::new() };
                blocks.push(Block::Buttons(vec![spot.button("add", "Add", Some(ask))]));
            }
            Kind::Record(fields) => {
                let mut more = Vec::new();
                for (at, field) in fields.iter().enumerate() {
                    let inner = spot.into(at, Step::Name(field.name.to_owned()));
                    let Some(item) = value.get(field.name) else {
                        let name = format!("Choose {}: {}", inner.name, field.explanation);
                        more.push(button(format!("{}.add", inner.id), field.name, name, None));
                        continue;
                    };
                    let mut inside = vec![
                        Block::Text(Words::new(field.name, Look::Strong)),
                        Block::Text(Words::new(field.explanation, Look::Small)),
                    ];
                    self.add(&field.kind, item, &inner, &mut inside);
                    if !field.required {
                        inside.push(Block::Buttons(vec![inner.button("remove", "Remove", None)]));
                    }
                    blocks.push(inner.card(inside));
                }
                if !more.is_empty() {
                    blocks.push(Block::Text(Words::new("Not chosen yet:", Look::Small)));
                    blocks.push(Block::Buttons(more));
                }
            }
            Kind::Nothing => {}
            Kind::Either(kinds) => {
                let chosen = self.sort(&id, kinds, value);
                let options = kinds.iter().map(|kind| sort_name(kind).to_owned()).collect();
                let (id, name) = (format!("{id}.sort"), format!("{name}: what it is"));
                blocks.push(Block::Choice(Choice { id, name, options, chosen }));
                if let Some(kind) = kinds.get(chosen) {
                    self.add(kind, value, spot, blocks);
                }
            }
            Kind::Private(kind) => {
                let spot = Spot { id, name, private: true, faults: spot.faults, path: spot.path.clone() };
                self.add(kind, value, &spot, blocks);
            }
        }
    }

    /// Does to `value` what was done to one of its blocks. `rest` is the id after that of the setting. `None`: nothing
    /// has to change.
    pub fn change(&mut self, kind: &Kind, value: &Value, id: &str, rest: &str, act: &Act) -> Result<Option<Value>, String> {
        // Steps are numbers; what a button does is a word.
        let what = rest.rsplit('.').next().filter(|last| last.parse::<usize>().is_err()).unwrap_or_default();
        let steps: Vec<usize> = rest.split('.').filter_map(|step| step.parse().ok()).collect();
        let mut new = value.clone();
        match (what, act) {
            ("", act) => {
                let Some((kind, spot, place)) = self.at(kind, &mut new, id.to_owned(), &steps) else { return Ok(None) };
                match (kind, act) {
                    (Kind::OnOff, Act::Switch(_, on)) => *spot = json!(on),
                    (Kind::Choice(choices), Act::Choose(_, at)) => {
                        let Some((name, _)) = choices.get(*at) else { return Ok(None) };
                        *spot = json!(name);
                    }
                    (Kind::Whole { .. } | Kind::Number { .. }, Act::Type(_, text)) => {
                        *spot = number(kind, text);
                        self.texts.insert(place, text.clone());
                    }
                    (Kind::Text | Kind::TextThat(_), Act::Type(_, text)) => *spot = json!(text),
                    _ => return Ok(None),
                }
            }
            ("sort", Act::Choose(_, at)) => {
                let Some((kinds, spot, place)) = self.sorts_at(kind, &mut new, id.to_owned(), &steps) else { return Ok(None) };
                let Some(kind) = kinds.get(*at).filter(|_| self.sort(&place, kinds, spot) != *at) else { return Ok(None) };
                if !kind.faults(spot).is_empty() {
                    *spot = start(kind);
                }
                self.forget(&place);
                self.sorts.insert(place, *at);
            }
            ("add", Act::Press(_)) => self.add_to(kind, &mut new, id, &steps),
            ("add", Act::Type(_, name)) => {
                let Some((Kind::Table(kind) | Kind::TableOf(_, kind), Value::Object(table), place)) =
                    self.at(kind, &mut new, id.to_owned(), &steps)
                else {
                    return Ok(None);
                };
                is_free(table, name)?;
                table.insert(name.clone(), start(kind));
                self.forget(&place);
            }
            ("remove" | "up" | "rename", act) => {
                let Some((at, above)) = steps.split_last() else { return Ok(None) };
                let Some((kind, spot, place)) = self.at(kind, &mut new, id.to_owned(), above) else { return Ok(None) };
                match (kind, spot, what, act) {
                    (_, Value::Array(items), "remove", _) if *at < items.len() => drop(items.remove(*at)),
                    (_, Value::Array(items), "up", _) if (1..items.len()).contains(at) => items.swap(at - 1, *at),
                    (Kind::Record(fields), Value::Object(table), "remove", _) => {
                        fields.get(*at).and_then(|field| table.remove(field.name));
                    }
                    (_, Value::Object(table), "remove", _) => {
                        name_at(table, *at).and_then(|name| table.remove(&name));
                    }
                    (_, Value::Object(table), "rename", Act::Type(_, name)) => {
                        let Some(old) = name_at(table, *at).filter(|old| old != name) else { return Ok(None) };
                        is_free(table, name)?;
                        if let Some(value) = table.remove(&old) {
                            table.insert(name.clone(), value);
                        }
                    }
                    _ => return Ok(None),
                }
                self.forget(&place);
            }
            _ => return Ok(None),
        }
        Ok(Some(new))
    }

    /// The numbers of what stands under this changed, so what was kept by number is of something else.
    fn forget(&mut self, id: &str) {
        let under = format!("{id}.");
        self.texts.retain(|kept, _| kept != id && !kept.starts_with(&under));
        self.sorts.retain(|kept, _| !kept.starts_with(&under));
    }

    /// A new item of a list, or a field of a record that is not there yet.
    fn add_to(&self, kind: &Kind, value: &mut Value, id: &str, steps: &[usize]) {
        if let Some((Kind::List(kind), Value::Array(items), _)) = self.at(kind, value, id.to_owned(), steps) {
            return items.push(start(kind));
        }
        let Some((at, above)) = steps.split_last() else { return };
        if let Some((Kind::Record(fields), Value::Object(table), _)) = self.at(kind, value, id.to_owned(), above) {
            if let Some(field) = fields.get(*at) {
                table.insert(field.name.to_owned(), start(&field.kind));
            }
        }
    }

    /// What is there after these steps, with its own kind and its id.
    fn at<'k, 'v>(&self, kind: &'k Kind, value: &'v mut Value, id: String, steps: &[usize]) -> Option<(&'k Kind, &'v mut Value, String)> {
        match kind {
            Kind::Private(kind) => return self.at(kind, value, id, steps),
            Kind::Either(kinds) => return self.at(kinds.get(self.sort(&id, kinds, value))?, value, id, steps),
            _ => {}
        }
        let Some((at, steps)) = steps.split_first() else { return Some((kind, value, id)) };
        let (kind, value) = step(kind, value, *at)?;
        self.at(kind, value, format!("{id}.{at}"), steps)
    }

    /// The sorts that are possible after these steps.
    fn sorts_at<'k, 'v>(&self, kind: &'k Kind, value: &'v mut Value, id: String, steps: &[usize]) -> Option<(&'k [Kind], &'v mut Value, String)> {
        match (kind, steps.split_first()) {
            (Kind::Private(kind), _) => self.sorts_at(kind, value, id, steps),
            (Kind::Either(kinds), None) => Some((kinds, value, id)),
            (Kind::Either(kinds), _) => self.sorts_at(kinds.get(self.sort(&id, kinds, value))?, value, id, steps),
            (kind, Some((at, steps))) => {
                let (kind, value) = step(kind, value, *at)?;
                self.sorts_at(kind, value, format!("{id}.{at}"), steps)
            }
            _ => None,
        }
    }
}

/// One step into a list, table or record.
fn step<'k, 'v>(kind: &'k Kind, value: &'v mut Value, at: usize) -> Option<(&'k Kind, &'v mut Value)> {
    match kind {
        Kind::List(kind) => Some((kind, value.as_array_mut()?.get_mut(at)?)),
        Kind::Table(kind) | Kind::TableOf(_, kind) => Some((kind, value.as_object_mut()?.values_mut().nth(at)?)),
        Kind::Record(fields) => {
            let field = fields.get(at)?;
            Some((&field.kind, value.get_mut(field.name)?))
        }
        _ => None,
    }
}

fn name_at(table: &Map<String, Value>, at: usize) -> Option<String> {
    table.keys().nth(at).cloned()
}

fn is_free(table: &Map<String, Value>, name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("Type a name.".to_owned());
    }
    if table.contains_key(name) { Err(format!("{name} is there already.")) } else { Ok(()) }
}

/// The number that was typed, or the text when it is none: then the kind says what is wrong with it.
fn number(kind: &Kind, text: &str) -> Value {
    let trimmed = text.trim();
    let whole = trimmed.parse::<i64>().ok().map(|number| json!(number));
    let broken = || trimmed.replace(',', ".").parse::<f64>().ok().filter(|number| number.is_finite());
    let found = if matches!(kind, Kind::Whole { .. }) { whole } else { whole.or_else(|| broken().map(|number| json!(number))) };
    found.unwrap_or_else(|| json!(text))
}
