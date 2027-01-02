//! Reads an abbreviation such as `ul>li.item$*3{text}`.

/// A piece of a name, a value or a text.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Part {
    Text(String),
    /// `${1:name}`.
    Field { index: u32, name: String },
    /// `${name}`, a variable of the settings.
    Variable(String),
    /// `$$@-3`: the number of the repetition.
    Number { digits: usize, backwards: bool, from: usize, outer: usize },
    /// `$#`: the wrapped text.
    Wrapped,
}

pub(crate) type Parts = Vec<Part>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Quote {
    None,
    Single,
    Double,
    /// `{...}`.
    Braces,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AttributeRead {
    /// `None` for a value without a name.
    pub name: Option<Parts>,
    pub value: Option<Parts>,
    pub quote: Quote,
    /// `name.`: stands without a value.
    pub boolean: bool,
    /// `!name`: is written only with a value.
    pub implied: bool,
    /// `..class`.
    pub double: bool,
}

/// `*3`; `None` for as many as there are wrapped lines.
pub(crate) type Times = Option<Option<usize>>;

#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Element {
    pub name: Option<Parts>,
    pub attributes: Option<Vec<AttributeRead>>,
    pub text: Option<Parts>,
    pub children: Vec<Item>,
    pub times: Times,
    pub closed: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Item {
    Element(Element),
    Group { items: Vec<Item>, times: Times },
}

/// Elements and groups deeper in each other than this are refused.
const DEEPEST: usize = 100;

pub(crate) struct Reader<'a> {
    text: &'a [char],
    at: usize,
    /// Names such as `Foo.Bar`, and classes such as `.{style}`.
    jsx: bool,
}

/// The letters of a name that are not letters or digits.
fn in_name(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '-' | '_' | ':' | '!')
}

fn in_class(ch: char) -> bool {
    !ch.is_whitespace() && !matches!(ch, '.' | '#' | '[' | ']' | '{' | '}' | '(' | ')' | '>' | '+' | '^' | '*' | '/' | '"' | '\'' | '$')
}

fn push(parts: &mut Parts, ch: char) {
    match parts.last_mut() {
        Some(Part::Text(text)) => text.push(ch),
        _ => parts.push(Part::Text(ch.to_string())),
    }
}

/// Reads the whole abbreviation. The error is a sentence for the person.
pub(crate) fn read(abbreviation: &str, jsx: bool) -> Result<Vec<Item>, String> {
    let text: Vec<char> = abbreviation.trim().chars().collect();
    let mut reader = Reader { text: &text, at: 0, jsx };
    let items = reader.items(0)?;
    if reader.at < text.len() {
        return Err(reader.unexpected());
    }
    Ok(items)
}

impl Reader<'_> {
    fn peek(&self) -> Option<char> {
        self.text.get(self.at).copied()
    }

    fn after(&self) -> Option<char> {
        self.text.get(self.at + 1).copied()
    }

    fn eat(&mut self, ch: char) -> bool {
        let is = self.peek() == Some(ch);
        self.at += usize::from(is);
        is
    }

    fn unexpected(&self) -> String {
        let sign = self.peek().map_or_else(String::new, |ch| format!(" \u{201c}{ch}\u{201d}"));
        format!("The sign{sign} at {} does not belong in an abbreviation.", self.at + 1)
    }

    fn digits(&mut self) -> Option<usize> {
        let start = self.at;
        while self.peek().is_some_and(|ch| ch.is_ascii_digit()) {
            self.at += 1;
        }
        self.text[start..self.at].iter().collect::<String>().parse().ok()
    }

    /// The elements of one level and those below them, up to the end or a `)`.
    fn items(&mut self, depth: usize) -> Result<Vec<Item>, String> {
        // The open levels, the outermost first.
        let mut levels: Vec<Vec<Item>> = vec![Vec::new()];
        let up = |levels: &mut Vec<Vec<Item>>| {
            if levels.len() > 1 {
                let below = levels.pop().unwrap_or_default();
                match levels.last_mut().and_then(|level| level.last_mut()) {
                    Some(Item::Element(element)) => element.children = below,
                    Some(Item::Group { items, .. }) => items.extend(below),
                    None => {}
                }
            }
        };
        loop {
            let depth = depth + levels.len();
            if depth > DEEPEST {
                return Err("This abbreviation has too many elements in each other.".to_owned());
            }
            let item = if self.eat('(') {
                let items = self.items(depth)?;
                // A group at the end can be open still.
                self.eat(')');
                let times = self.times();
                Some(Item::Group { items, times })
            } else {
                self.element()?.map(Item::Element)
            };
            let any = item.is_some();
            if let Some(level) = levels.last_mut() {
                level.extend(item);
            }
            match self.peek() {
                Some('>') if levels.last().is_some_and(|level| !level.is_empty()) => {
                    self.at += 1;
                    levels.push(Vec::new());
                }
                Some('+') => self.at += 1,
                Some('^') => {
                    self.at += 1;
                    up(&mut levels);
                }
                None | Some(')') => break,
                // An element can follow another without a sign.
                _ if any => {}
                _ => return Err(self.unexpected()),
            }
        }
        while levels.len() > 1 {
            up(&mut levels);
        }
        Ok(levels.pop().unwrap_or_default())
    }

    fn times(&mut self) -> Times {
        self.eat('*').then(|| self.digits())
    }

    fn element(&mut self) -> Result<Option<Element>, String> {
        let start = self.at;
        let mut element = Element { name: self.name(), ..Element::default() };
        loop {
            match self.peek() {
                Some(sign @ ('.' | '#')) => {
                    self.at += 1;
                    let attribute = self.short(sign);
                    element.attributes.get_or_insert_default().push(attribute);
                }
                Some('[') => {
                    self.at += 1;
                    let attributes = self.attributes()?;
                    element.attributes.get_or_insert_default().extend(attributes);
                }
                Some('{') if element.text.is_none() => element.text = Some(self.braces(true)),
                Some('*') if self.at > start && element.times.is_none() => element.times = self.times(),
                Some('/') if self.at > start && !element.closed => {
                    self.at += 1;
                    element.closed = true;
                }
                _ => break,
            }
        }
        Ok((self.at > start).then_some(element))
    }

    /// The part that starts with `$`, or `None` when it is just that sign.
    fn dollar(&mut self) -> Option<Part> {
        let start = self.at;
        self.at += 1;
        if self.eat('#') {
            return Some(Part::Wrapped);
        }
        if self.eat('{') {
            let index = self.digits();
            let named = index.is_none() || self.eat(':');
            let (mut name, mut depth) = (String::new(), 0);
            while let Some(ch) = self.peek() {
                match ch {
                    '}' if depth == 0 => break,
                    '}' => depth -= 1,
                    '{' => depth += 1,
                    _ => {}
                }
                name.push(ch);
                self.at += 1;
            }
            if self.eat('}') && (named || name.is_empty()) {
                return Some(match index {
                    Some(index) => Part::Field { index: u32::try_from(index).unwrap_or(0), name },
                    None => Part::Variable(name),
                });
            }
            self.at = start;
            return None;
        }
        while self.eat('$') {}
        let digits = self.at - start;
        let (mut outer, mut backwards, mut from) = (0, false, 1);
        if self.peek() == Some('@') && self.after().is_some_and(|ch| matches!(ch, '^' | '-') || ch.is_ascii_digit()) {
            self.at += 1;
            while self.eat('^') {
                outer += 1;
            }
            backwards = self.eat('-');
            from = self.digits().unwrap_or(1);
        }
        Some(Part::Number { digits, backwards, from, outer })
    }

    /// Adds the next sign to the parts: an escaped one, one with a `$`, or the sign itself.
    fn next(&mut self, parts: &mut Parts) {
        match self.peek() {
            Some('\\') => {
                self.at += 1;
                if let Some(ch) = self.peek() {
                    self.at += 1;
                    push(parts, ch);
                }
            }
            Some('$') => match self.dollar() {
                Some(part) => parts.push(part),
                None => {
                    self.at += 1;
                    push(parts, '$');
                }
            },
            Some(ch) => {
                self.at += 1;
                push(parts, ch);
            }
            None => {}
        }
    }

    fn name(&mut self) -> Option<Parts> {
        let mut parts = Parts::new();
        let component = self.jsx && self.peek().is_some_and(char::is_uppercase);
        while let Some(ch) = self.peek() {
            let dotted = component && ch == '.' && self.after().is_some_and(char::is_uppercase);
            if !in_name(ch) && !matches!(ch, '\\' | '$') && !dotted {
                break;
            }
            self.next(&mut parts);
        }
        (!parts.is_empty()).then_some(parts)
    }

    /// The value after `.` or `#`.
    fn short(&mut self, sign: char) -> AttributeRead {
        let name = if sign == '.' { "class" } else { "id" };
        let double = sign == '.' && self.peek() == Some('.');
        self.at += usize::from(double);
        let mut quote = Quote::None;
        let mut value = Parts::new();
        match self.peek() {
            Some('"' | '\'') => value = self.quoted().unwrap_or_default(),
            Some('{') if self.jsx => {
                quote = Quote::Braces;
                value = self.braces(false);
            }
            _ => {
                while let Some(ch) = self.peek() {
                    // `w-1/2` is one class.
                    let fraction = ch == '/'
                        && self.at > 0
                        && self.text[self.at - 1].is_ascii_digit()
                        && self.after().is_some_and(|ch| ch.is_ascii_digit());
                    if !in_class(ch) && !matches!(ch, '\\' | '$') && !fraction {
                        break;
                    }
                    self.next(&mut value);
                }
            }
        }
        AttributeRead {
            name: Some(vec![Part::Text(name.to_owned())]),
            value: (!value.is_empty()).then_some(value),
            quote,
            boolean: false,
            implied: false,
            double,
        }
    }

    /// A text in quotes; `None` when the last quote is missing.
    fn quoted(&mut self) -> Option<Parts> {
        let quote = self.peek()?;
        self.at += 1;
        let mut parts = Parts::new();
        while let Some(ch) = self.peek() {
            if ch == quote {
                self.at += 1;
                return Some(parts);
            }
            self.next(&mut parts);
        }
        None
    }

    /// The text in `{}`. Braces in it count in pairs. `parts`: it has fields, numbers and so on.
    fn braces(&mut self, parts: bool) -> Parts {
        self.at += 1;
        let (mut out, mut depth) = (Parts::new(), 0);
        while let Some(ch) = self.peek() {
            match ch {
                '}' if depth == 0 => {
                    self.at += 1;
                    break;
                }
                '}' => depth -= 1,
                '{' => depth += 1,
                _ => {}
            }
            if parts {
                self.next(&mut out);
            } else {
                self.at += 1;
                push(&mut out, ch);
            }
        }
        out
    }

    /// The attributes up to `]` or the end.
    fn attributes(&mut self) -> Result<Vec<AttributeRead>, String> {
        let mut attributes = Vec::new();
        loop {
            while self.peek().is_some_and(char::is_whitespace) {
                self.at += 1;
            }
            match self.peek() {
                None => return Ok(attributes),
                Some(']') => {
                    self.at += 1;
                    return Ok(attributes);
                }
                Some(ch @ ('"' | '\'')) => {
                    let quote = if ch == '"' { Quote::Double } else { Quote::Single };
                    let value = Some(self.quoted().ok_or("A quote in this abbreviation is not closed.")?);
                    attributes.push(AttributeRead {
                        name: None,
                        value,
                        quote,
                        boolean: false,
                        implied: false,
                        double: false,
                    });
                    continue;
                }
                _ => {}
            }
            let mut name = self.bare(true);
            let implied = take_mark(&mut name, |text| text.strip_prefix('!').map(str::to_owned));
            let (mut value, mut quote, mut boolean) = (None, Quote::None, false);
            if self.eat('=') {
                match self.peek() {
                    Some(ch @ ('"' | '\'')) => {
                        quote = if ch == '"' { Quote::Double } else { Quote::Single };
                        value = Some(self.quoted().ok_or("A quote in this abbreviation is not closed.")?);
                    }
                    Some('{') => {
                        quote = Quote::Braces;
                        value = Some(self.braces(false));
                    }
                    _ => value = Some(self.bare(false)).filter(|value| !value.is_empty()),
                }
                if self.peek() == Some('=') {
                    return Err(self.unexpected());
                }
            } else {
                boolean = take_mark(&mut name, |text| text.strip_suffix('.').map(str::to_owned));
            }
            if name.is_empty() {
                return Err(self.unexpected());
            }
            attributes.push(AttributeRead { name: Some(name), value, quote, boolean, implied, double: false });
        }
    }

    /// A name or a value without quotes: up to a space, a `=` or the `]` of the list.
    fn bare(&mut self, is_name: bool) -> Parts {
        let (mut parts, mut depth) = (Parts::new(), 0);
        while let Some(ch) = self.peek() {
            match ch {
                '[' => depth += 1,
                ']' if depth == 0 => break,
                ']' => depth -= 1,
                '=' if is_name || depth == 0 => break,
                _ if ch.is_whitespace() => break,
                _ => {}
            }
            self.next(&mut parts);
        }
        parts
    }
}

/// Takes a mark from the first or the last text of a name.
fn take_mark(name: &mut Parts, strip: impl Fn(&str) -> Option<String>) -> bool {
    let [Part::Text(text)] = &mut name[..] else { return false };
    let Some(rest) = strip(text).filter(|rest| !rest.is_empty()) else { return false };
    *text = rest;
    true
}
