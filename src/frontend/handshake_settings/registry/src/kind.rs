use serde_json::Value;

/// What a setting can hold.
#[derive(Clone, Debug)]
pub enum Kind {
    OnOff,
    Whole { least: i64, most: i64 },
    Number { least: f64, most: f64 },
    Text,
    /// Text that has to pass a check, which says what is wrong with it.
    TextThat(fn(&str) -> Result<(), String>),
    /// One of these. Beside each is what it means in plain words.
    Choice(&'static [(&'static str, &'static str)]),
    List(Box<Kind>),
    /// Any names, each with a value of this kind.
    Table(Box<Kind>),
    /// A table whose names have to pass a check, which says what is wrong with a name.
    TableOf(fn(&str) -> Result<(), String>, Box<Kind>),
    /// Only these names.
    Record(Vec<Field>),
    /// `null`, which means: nothing chosen.
    Nothing,
    Either(Vec<Kind>),
    /// May hold a password or key, such as a variable for a program. It is never exported.
    Private(Box<Kind>),
}

#[derive(Clone, Debug)]
pub struct Field {
    pub name: &'static str,
    pub explanation: &'static str,
    pub kind: Kind,
    pub required: bool,
}

/// A step into a value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    Name(String),
    At(usize),
}

/// What is wrong in a value, and where in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fault {
    pub path: Vec<Step>,
    pub text: String,
}

impl Kind {
    pub fn list(kind: Kind) -> Self {
        Self::List(Box::new(kind))
    }

    pub fn table(kind: Kind) -> Self {
        Self::Table(Box::new(kind))
    }

    pub fn table_of(name: fn(&str) -> Result<(), String>, kind: Kind) -> Self {
        Self::TableOf(name, Box::new(kind))
    }

    pub fn or_nothing(kind: Kind) -> Self {
        Self::Either(vec![kind, Self::Nothing])
    }

    /// Everything that is wrong with `value`; empty when it can be used.
    pub fn faults(&self, value: &Value) -> Vec<Fault> {
        let mut faults = Vec::new();
        self.check(value, &mut Vec::new(), &mut faults);
        faults
    }

    /// Tables are added to by a place that counts more; everything else is replaced.
    pub fn is_added_to(&self) -> bool {
        matches!(self, Self::Table(_) | Self::TableOf(..) | Self::Record(_))
    }

    /// What can stand at this step into a value.
    pub fn inside(&self, step: &Step) -> Option<&Kind> {
        match (self, step) {
            (Self::List(kind), Step::At(_)) => Some(kind),
            (Self::Table(kind) | Self::TableOf(_, kind), Step::Name(_)) => Some(kind),
            (Self::Record(fields), Step::Name(name)) => {
                fields.iter().find(|field| field.name == name).map(|field| &field.kind)
            }
            (Self::Either(kinds), step) => kinds.iter().find_map(|kind| kind.inside(step)),
            (Self::Private(kind), step) => kind.inside(step),
            _ => None,
        }
    }

    /// What it can hold, as the end of "This has to be ...".
    pub fn words(&self) -> String {
        match self {
            Self::OnOff => "true or false".to_owned(),
            Self::Whole { least, most } => format!("a whole number from {least} to {most}"),
            Self::Number { least, most } => format!("a number from {least} to {most}"),
            Self::Text | Self::TextThat(_) => "text".to_owned(),
            Self::Choice(choices) => {
                let names: Vec<_> = choices.iter().map(|(name, _)| format!("\"{name}\"")).collect();
                format!("one of {}", names.join(", "))
            }
            Self::List(_) => "a list".to_owned(),
            Self::Table(_) | Self::TableOf(..) | Self::Record(_) => "a table".to_owned(),
            Self::Nothing => "null".to_owned(),
            Self::Either(kinds) => kinds.iter().map(Self::words).collect::<Vec<_>>().join(", or "),
            Self::Private(kind) => kind.words(),
        }
    }

    /// Whether the value is of this sort at all, whatever is in it.
    fn resembles(&self, value: &Value) -> bool {
        match self {
            Self::OnOff => value.is_boolean(),
            Self::Whole { .. } | Self::Number { .. } => value.is_number(),
            Self::Text | Self::TextThat(_) | Self::Choice(_) => value.is_string(),
            Self::List(_) => value.is_array(),
            Self::Table(_) | Self::TableOf(..) | Self::Record(_) => value.is_object(),
            Self::Nothing => value.is_null(),
            Self::Either(kinds) => kinds.iter().any(|kind| kind.resembles(value)),
            Self::Private(kind) => kind.resembles(value),
        }
    }

    fn check(&self, value: &Value, path: &mut Vec<Step>, faults: &mut Vec<Fault>) {
        let mut wrong = |text: String| faults.push(Fault { path: path.clone(), text });
        if !self.resembles(value) {
            return wrong(format!("This has to be {}.", self.words()));
        }
        match (self, value) {
            (Self::Whole { least, most }, value) => {
                if !value.as_i64().is_some_and(|number| (*least..=*most).contains(&number)) {
                    wrong(format!("This has to be {}.", self.words()));
                }
            }
            (Self::Number { least, most }, value) => {
                if !value.as_f64().is_some_and(|number| number >= *least && number <= *most) {
                    wrong(format!("This has to be {}.", self.words()));
                }
            }
            (Self::TextThat(is_right), Value::String(text)) => {
                if let Err(why) = is_right(text) {
                    wrong(why);
                }
            }
            (Self::Choice(choices), Value::String(text)) => {
                if !choices.iter().any(|(name, _)| name == text) {
                    wrong(format!("This has to be {}.", self.words()));
                }
            }
            (Self::List(kind), Value::Array(values)) => {
                for (at, value) in values.iter().enumerate() {
                    path.push(Step::At(at));
                    kind.check(value, path, faults);
                    path.pop();
                }
            }
            (Self::Table(kind), Value::Object(values)) => {
                for (name, value) in values {
                    path.push(Step::Name(name.clone()));
                    kind.check(value, path, faults);
                    path.pop();
                }
            }
            (Self::TableOf(is_right, kind), Value::Object(values)) => {
                for (name, value) in values {
                    path.push(Step::Name(name.clone()));
                    match is_right(name) {
                        Ok(()) => kind.check(value, path, faults),
                        Err(text) => faults.push(Fault { path: path.clone(), text }),
                    }
                    path.pop();
                }
            }
            (Self::Record(fields), Value::Object(values)) => {
                for field in fields.iter().filter(|field| field.required && !values.contains_key(field.name)) {
                    wrong(format!("\"{}\" is missing.", field.name));
                }
                for (name, value) in values {
                    path.push(Step::Name(name.clone()));
                    match fields.iter().find(|field| field.name == name) {
                        Some(field) => field.kind.check(value, path, faults),
                        None => faults.push(Fault { path: path.clone(), text: format!("Handshake does not know \"{name}\" here.") }),
                    }
                    path.pop();
                }
            }
            (Self::Either(kinds), value) => {
                let tries = kinds.iter().filter(|kind| kind.resembles(value)).map(|kind| {
                    let mut found = Vec::new();
                    kind.check(value, path, &mut found);
                    found
                });
                if let Some(fewest) = tries.min_by_key(Vec::len) {
                    faults.extend(fewest);
                }
            }
            (Self::Private(kind), value) => kind.check(value, path, faults),
            _ => {}
        }
    }
}
