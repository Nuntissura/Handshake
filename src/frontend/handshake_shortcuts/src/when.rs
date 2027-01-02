//! The conditions of VS Code ("when" clauses): `editorTextFocus && !editorReadonly`, `editorLangId == rust`.

use std::collections::{HashMap, HashSet};
use std::fmt;

use regex::Regex;

use crate::context::{Context, Value, PLACES};

/// Above this number of different questions two conditions count as able to hold together.
const MOST_QUESTIONS: usize = 14;

/// A condition on where the person works. It keeps the text it was read from.
#[derive(Clone, Debug)]
pub struct When {
    text: String,
    rule: Rule,
}

#[derive(Clone, Debug)]
enum Rule {
    Const(bool),
    Ask(Question),
    Not(Box<Rule>),
    All(Vec<Rule>),
    Any(Vec<Rule>),
}

#[derive(Clone, Debug)]
struct Question {
    name: String,
    test: Test,
}

#[derive(Clone, Debug)]
enum Test {
    Set,
    Is(String),
    Matches(Regex),
    In(String),
    Compare(Order, f64),
}

#[derive(Clone, Copy, Debug)]
enum Order {
    Less,
    LessOrEqual,
    More,
    MoreOrEqual,
}

impl Default for When {
    fn default() -> Self {
        Self { text: String::new(), rule: Rule::Const(true) }
    }
}

impl PartialEq for When {
    fn eq(&self, other: &Self) -> bool {
        let squeeze = |text: &str| text.split_whitespace().collect::<String>();
        squeeze(&self.text) == squeeze(&other.text)
    }
}

impl fmt::Display for When {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl When {
    /// An empty text always holds.
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(Self::default());
        }
        let mut reader = Reader { rest: text };
        let rule = reader.any()?;
        if !reader.rest.trim_start().is_empty() {
            return Err(format!("\"{}\" is not expected in the condition", reader.rest.trim()));
        }
        Ok(Self { text: text.to_owned(), rule })
    }

    pub(crate) fn always(&self) -> bool {
        self.text.is_empty()
    }

    pub fn holds(&self, context: &Context) -> bool {
        self.rule.holds(&|question| question.holds(context))
    }

    /// Whether both conditions can hold at one moment.
    pub(crate) fn can_meet(&self, other: &Self) -> bool {
        let mut questions = HashMap::new();
        self.rule.collect(&mut questions);
        other.rule.collect(&mut questions);
        let questions: Vec<(String, &Question)> = questions.into_iter().collect();
        if questions.len() > MOST_QUESTIONS {
            return true;
        }
        (0..1_u32 << questions.len()).any(|answers| {
            let yes: HashSet<&str> = questions
                .iter()
                .enumerate()
                .filter_map(|(index, (id, _))| (answers >> index & 1 == 1).then_some(id.as_str()))
                .collect();
            let answer = |question: &Question| yes.contains(question.id().as_str());
            possible(questions.iter().filter(|(id, _)| yes.contains(id.as_str())).map(|(_, question)| *question))
                && self.rule.holds(&answer)
                && other.rule.holds(&answer)
        })
    }
}

/// Whether these questions can all be answered with yes: one place, and one value for a name.
fn possible<'a>(yes: impl Iterator<Item = &'a Question>) -> bool {
    let mut place = false;
    let mut values: HashMap<&str, &str> = HashMap::new();
    for question in yes {
        match &question.test {
            Test::Set if PLACES.contains(&question.name.as_str()) => {
                if std::mem::replace(&mut place, true) {
                    return false;
                }
            }
            Test::Is(value) => {
                if values.insert(&question.name, value).is_some_and(|other| other != value) {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

impl Rule {
    fn holds(&self, answer: &dyn Fn(&Question) -> bool) -> bool {
        match self {
            Self::Const(value) => *value,
            Self::Ask(question) => answer(question),
            Self::Not(rule) => !rule.holds(answer),
            Self::All(rules) => rules.iter().all(|rule| rule.holds(answer)),
            Self::Any(rules) => rules.iter().any(|rule| rule.holds(answer)),
        }
    }

    fn collect<'a>(&'a self, into: &mut HashMap<String, &'a Question>) {
        match self {
            Self::Const(_) => {}
            Self::Ask(question) => {
                into.insert(question.id(), question);
            }
            Self::Not(rule) => rule.collect(into),
            Self::All(rules) | Self::Any(rules) => rules.iter().for_each(|rule| rule.collect(into)),
        }
    }
}

impl Question {
    /// The same text for the same question.
    fn id(&self) -> String {
        match &self.test {
            Test::Matches(pattern) => format!("{} =~ {}", self.name, pattern.as_str()),
            test => format!("{} {test:?}", self.name),
        }
    }

    fn holds(&self, context: &Context) -> bool {
        let value = context.get(&self.name);
        let text = || match value {
            Some(Value::Text(text)) => Some(text.clone()),
            Some(Value::Number(number)) => Some(number.to_string()),
            _ => None,
        };
        match &self.test {
            Test::Set => value.is_some_and(|value| match value {
                Value::Yes | Value::List(_) => true,
                Value::Text(text) => !text.is_empty(),
                Value::Number(number) => *number != 0.0,
            }),
            Test::Is(wanted) => text().is_some_and(|text| text == *wanted),
            Test::Matches(pattern) => text().is_some_and(|text| pattern.is_match(&text)),
            Test::In(list) => match (text(), context.get(list)) {
                (Some(text), Some(Value::List(entries))) => entries.contains(&text),
                _ => false,
            },
            Test::Compare(order, limit) => match value {
                Some(Value::Number(number)) => match order {
                    Order::Less => number < limit,
                    Order::LessOrEqual => number <= limit,
                    Order::More => number > limit,
                    Order::MoreOrEqual => number >= limit,
                },
                _ => false,
            },
        }
    }
}

struct Reader<'a> {
    rest: &'a str,
}

impl<'a> Reader<'a> {
    fn take(&mut self, sign: &str) -> bool {
        self.rest = self.rest.trim_start();
        let found = self.rest.strip_prefix(sign);
        self.rest = found.unwrap_or(self.rest);
        found.is_some()
    }

    fn any(&mut self) -> Result<Rule, String> {
        let mut rules = vec![self.all()?];
        while self.take("||") {
            rules.push(self.all()?);
        }
        Ok(if rules.len() == 1 { rules.remove(0) } else { Rule::Any(rules) })
    }

    fn all(&mut self) -> Result<Rule, String> {
        let mut rules = vec![self.one()?];
        while self.take("&&") {
            rules.push(self.one()?);
        }
        Ok(if rules.len() == 1 { rules.remove(0) } else { Rule::All(rules) })
    }

    fn one(&mut self) -> Result<Rule, String> {
        if self.take("!") {
            return Ok(Rule::Not(Box::new(self.one()?)));
        }
        if self.take("(") {
            let rule = self.any()?;
            return if self.take(")") { Ok(rule) } else { Err("a \")\" is missing in the condition".to_owned()) };
        }
        let name = self.word()?;
        let ask = |test| Rule::Ask(Question { name: name.clone(), test });
        if self.take("=~") {
            return Ok(ask(Test::Matches(self.pattern()?)));
        }
        for (sign, wanted) in [("===", true), ("==", true), ("!==", false), ("!=", false)] {
            if self.take(sign) {
                let value = self.value()?;
                let (rule, holds) = match value.as_str() {
                    "true" => (ask(Test::Set), wanted),
                    "false" => (ask(Test::Set), !wanted),
                    _ => (ask(Test::Is(value)), wanted),
                };
                return Ok(if holds { rule } else { Rule::Not(Box::new(rule)) });
            }
        }
        for (sign, order) in
            [("<=", Order::LessOrEqual), (">=", Order::MoreOrEqual), ("<", Order::Less), (">", Order::More)]
        {
            if self.take(sign) {
                let value = self.value()?;
                let number = value.parse().map_err(|_| format!("\"{value}\" is not a number"))?;
                return Ok(ask(Test::Compare(order, number)));
            }
        }
        if self.take("in ") {
            return Ok(ask(Test::In(self.word()?)));
        }
        if self.take("not in ") {
            return Ok(Rule::Not(Box::new(ask(Test::In(self.word()?)))));
        }
        Ok(match name.as_str() {
            "true" => Rule::Const(true),
            "false" => Rule::Const(false),
            _ => ask(Test::Set),
        })
    }

    fn word(&mut self) -> Result<String, String> {
        self.rest = self.rest.trim_start();
        let end = self
            .rest
            .find(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '!' | '=' | '&' | '|' | '<' | '>' | '~' | '\''))
            .unwrap_or(self.rest.len());
        if end == 0 {
            return Err("the condition is not complete".to_owned());
        }
        let (word, rest) = self.rest.split_at(end);
        self.rest = rest;
        Ok(word.to_owned())
    }

    fn value(&mut self) -> Result<String, String> {
        if !self.take("'") {
            return self.word();
        }
        let (value, rest) = self.rest.split_once('\'').ok_or("a \"'\" is missing in the condition")?;
        self.rest = rest;
        Ok(value.to_owned())
    }

    /// `/pattern/` with the flags `i`, `m` and `s`.
    fn pattern(&mut self) -> Result<Regex, String> {
        if !self.take("/") {
            return Err("a pattern stands between two \"/\"".to_owned());
        }
        let mut escaped = false;
        let end = self
            .rest
            .find(|c: char| {
                let ends = c == '/' && !escaped;
                escaped = c == '\\' && !escaped;
                ends
            })
            .ok_or("a \"/\" is missing after the pattern")?;
        let pattern = self.rest[..end].replace("\\/", "/");
        self.rest = &self.rest[end + 1..];
        let flags_end = self.rest.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(self.rest.len());
        let flags: String = self.rest[..flags_end].chars().filter(|flag| "ims".contains(*flag)).collect();
        self.rest = &self.rest[flags_end..];
        let pattern = if flags.is_empty() { pattern } else { format!("(?{flags}){pattern}") };
        Regex::new(&pattern).map_err(|_| "this pattern cannot be read".to_owned())
    }
}
