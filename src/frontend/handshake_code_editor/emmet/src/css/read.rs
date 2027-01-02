//! Reads an abbreviation or the value of a snippet.

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Value {
    Word(String),
    /// `is_float`: typed with a dot.
    Number { value: f64, unit: String, is_float: bool },
    Color { rgb: [u8; 3], alpha: f64 },
    Text { text: String, quote: char },
    /// `tight`: stands right after what comes before it.
    Field { index: u32, name: String, tight: bool },
    Function { name: String, arguments: Vec<Vec<Value>> },
}

#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Property {
    pub name: Option<String>,
    /// The values between the commas.
    pub values: Vec<Vec<Value>>,
    pub important: bool,
    /// Came from a snippet.
    pub known: bool,
}

/// Functions deeper in each other than this are refused.
const DEEPEST: usize = 50;

struct Reader<'a> {
    text: &'a [char],
    at: usize,
}

fn is_word(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_'
}

/// Reads properties with `+` between them; with `is_value` one value without a name. The error is a sentence for the
/// person.
pub(crate) fn read(abbreviation: &str, is_value: bool) -> Result<Vec<Property>, String> {
    let text: Vec<char> = abbreviation.trim().chars().collect();
    let mut reader = Reader { text: &text, at: 0 };
    let mut properties = Vec::new();
    loop {
        properties.push(reader.property(is_value)?);
        if !reader.eat('+') {
            break;
        }
    }
    if reader.at < text.len() {
        return Err(reader.unexpected());
    }
    Ok(properties)
}

impl Reader<'_> {
    fn peek(&self) -> Option<char> {
        self.text.get(self.at).copied()
    }

    fn next_is(&self, is: impl Fn(char) -> bool) -> bool {
        self.text.get(self.at + 1).copied().is_some_and(is)
    }

    fn eat(&mut self, ch: char) -> bool {
        let is = self.peek() == Some(ch);
        self.at += usize::from(is);
        is
    }

    fn take(&mut self, is: impl Fn(char) -> bool) -> String {
        let start = self.at;
        while self.peek().is_some_and(&is) {
            self.at += 1;
        }
        self.text[start..self.at].iter().collect()
    }

    fn unexpected(&self) -> String {
        let sign = self.peek().map_or_else(String::new, |ch| format!(" \u{201c}{ch}\u{201d}"));
        format!("The sign{sign} at {} does not belong in an abbreviation.", self.at + 1)
    }

    fn property(&mut self, is_value: bool) -> Result<Property, String> {
        let mut property = Property::default();
        if !is_value && self.peek().is_some_and(|ch| is_word(ch) || ch == '@') {
            let start = self.at;
            let mark = if self.eat('@') { "@" } else { "" };
            let name = format!("{mark}{}", self.take(is_word));
            if self.peek() == Some('(') {
                // A function without a name before it: `lg(...)`.
                self.at = start;
            } else {
                property.name = Some(name);
                self.eat(':');
            }
        }
        property.values = self.values(!is_value, 0)?;
        property.important = self.eat('!');
        Ok(property)
    }

    /// Values up to a sign that ends them. `short`: the way a person types them, in which `-` stands between two
    /// values and a word ends at a digit.
    fn values(&mut self, short: bool, depth: usize) -> Result<Vec<Vec<Value>>, String> {
        if depth > DEEPEST {
            return Err("This abbreviation has too many functions in each other.".to_owned());
        }
        let mut all: Vec<Vec<Value>> = Vec::new();
        let mut own: Vec<Value> = Vec::new();
        let mut spaced = true;
        while let Some(ch) = self.peek() {
            let start = self.at;
            match ch {
                _ if ch.is_whitespace() => {
                    self.at += 1;
                    spaced = true;
                    continue;
                }
                ',' => {
                    self.at += 1;
                    all.push(std::mem::take(&mut own));
                    spaced = true;
                    continue;
                }
                ')' | '!' => break,
                '+' if short => break,
                ':' if short => self.at += 1,
                '-' if short && !self.next_is(|next| next.is_ascii_digit() || matches!(next, '.' | '-')) => self.at += 1,
                _ => {
                    let value = self.value(ch, short, spaced, depth)?;
                    // After a number without a unit and after a color, `-` only stands between two values.
                    let open = match &value {
                        Value::Number { unit, .. } => unit.is_empty(),
                        Value::Color { .. } => true,
                        _ => false,
                    };
                    own.push(value);
                    if open && short {
                        self.eat('-');
                    }
                }
            }
            if self.at == start {
                return Err(self.unexpected());
            }
            spaced = false;
        }
        if !own.is_empty() {
            all.push(own);
        }
        Ok(all)
    }

    fn value(&mut self, ch: char, short: bool, spaced: bool, depth: usize) -> Result<Value, String> {
        if ch == '$' && self.next_is(|next| next == '{') {
            return Ok(self.field(!spaced));
        }
        if let Some(number) = self.number() {
            return Ok(number);
        }
        match ch {
            '#' => Ok(self.color()),
            '"' | '\'' => {
                self.at += 1;
                let text = self.take(|other| other != ch);
                self.eat(ch);
                Ok(Value::Text { text, quote: ch })
            }
            _ => {
                let long = |ch: char| is_word(ch) || ch.is_ascii_digit() || ch == '-';
                let sign = |ch: char| is_word(ch) || matches!(ch, '%' | '/');
                let word = if matches!(ch, '$' | '@') || (ch == '-' && self.next_is(|next| next == '-')) {
                    // A variable: `$name`, `@name` or `--name`.
                    self.at += 1;
                    format!("{ch}{}", self.take(long))
                } else if is_word(ch) {
                    self.take(|ch| if short { sign(ch) } else { long(ch) })
                } else if ch == '.' {
                    self.at += 1;
                    format!(".{}", self.take(sign))
                } else if matches!(ch, '/' | '%') {
                    self.take(sign)
                } else if short {
                    return Err(self.unexpected());
                } else {
                    // A sign of a longer value, such as the one in `calc(1px + 2px)`.
                    self.at += 1;
                    ch.to_string()
                };
                if self.peek() != Some('(') {
                    return Ok(Value::Word(word));
                }
                self.at += 1;
                let arguments = self.values(false, depth + 1)?;
                self.eat(')');
                Ok(Value::Function { name: word, arguments })
            }
        }
    }

    fn field(&mut self, tight: bool) -> Value {
        self.at += 2;
        let index = self.take(|ch| ch.is_ascii_digit()).parse().unwrap_or(0);
        self.eat(':');
        let (mut name, mut depth) = (String::new(), 0);
        while let Some(ch) = self.peek() {
            self.at += 1;
            match ch {
                '}' if depth == 0 => break,
                '}' => depth -= 1,
                '{' => depth += 1,
                _ => {}
            }
            name.push(ch);
        }
        Value::Field { index, name, tight }
    }

    fn number(&mut self) -> Option<Value> {
        let start = self.at;
        let mut raw = if self.eat('-') { "-".to_owned() } else { String::new() };
        let whole = self.take(|ch| ch.is_ascii_digit());
        raw.push_str(&whole);
        let mut is_float = false;
        if self.peek() == Some('.') && (!whole.is_empty() || self.next_is(|next| next.is_ascii_digit())) {
            self.at += 1;
            is_float = true;
            raw.push('.');
            raw.push_str(&self.take(|ch| ch.is_ascii_digit()));
        }
        match raw.parse::<f64>() {
            Ok(value) => {
                let unit = if self.eat('%') { "%".to_owned() } else { self.take(is_word) };
                Some(Value::Number { value, unit, is_float })
            }
            Err(_) => {
                self.at = start;
                None
            }
        }
    }

    /// `#f`, `#af`, `#fc0`, `#ffcc00`, each with `.5` after it for what shines through, and `#t`.
    fn color(&mut self) -> Value {
        self.at += 1;
        if self.eat('t') {
            return Value::Color { rgb: [0; 3], alpha: 0.0 };
        }
        let start = self.at;
        while self.at - start < 8 && self.peek().is_some_and(|ch| ch.is_ascii_hexdigit()) {
            self.at += 1;
        }
        let digits: Vec<u8> = self.text[start..self.at].iter().map(|ch| ch.to_digit(16).unwrap_or(0) as u8).collect();
        let pair = |at: usize| digits.get(at).copied().unwrap_or(0) * 16 + digits.get(at + 1).copied().unwrap_or(0);
        let twice = |at: usize| digits[at] * 17;
        let (rgb, mut alpha) = match digits.len() {
            0 => ([0; 3], 1.0),
            1 => ([twice(0); 3], 1.0),
            2 => ([pair(0); 3], 1.0),
            3 => ([twice(0), twice(1), twice(2)], 1.0),
            4 => ([twice(0), twice(1), twice(2)], f64::from(twice(3)) / 255.0),
            8 => ([pair(0), pair(2), pair(4)], f64::from(pair(6)) / 255.0),
            _ => ([pair(0), pair(2), pair(4)], 1.0),
        };
        if self.peek() == Some('.') && self.next_is(|next| next.is_ascii_digit()) {
            self.at += 1;
            alpha = format!("0.{}", self.take(|ch| ch.is_ascii_digit())).parse().unwrap_or(1.0);
        }
        Value::Color { rgb, alpha }
    }
}
