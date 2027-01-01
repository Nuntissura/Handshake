use quick_xml::events::Event;
use quick_xml::Reader;

use crate::place::Lines;
use crate::{same, FormatError, FormatOptions, Problem, Severity};

/// One piece of a text, as written.
struct Piece<'a> {
    kind: Kind,
    text: &'a str,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Start,
    /// A start with `xml:space="preserve"`.
    StartExact,
    End,
    Space,
    Text,
    /// A whole element, comment or instruction.
    Other,
}

/// Puts each element on a line of its own where its parent holds only elements. An element with text in it stays exactly
/// as it is: a space there can belong to the data.
pub(crate) fn format(text: &str, options: &FormatOptions) -> Result<String, FormatError> {
    if let Some(problem) = check(text).into_iter().next() {
        return Err(FormatError::Syntax(format!("{} on line {}", problem.message, problem.start.line + 1)));
    }
    let pieces = cut(text).ok_or(FormatError::WouldChange)?;
    let indent = if options.insert_spaces { " ".repeat(options.tab_size) } else { "\t".to_owned() };
    let mut formatted = String::with_capacity(text.len());
    let (mut depth, mut blank, mut at) = (0_usize, false, 0);
    while at < pieces.len() {
        let piece = &pieces[at];
        if piece.kind == Kind::Space {
            // One empty line between elements stays.
            blank = piece.text.matches('\n').count() > 1;
            at += 1;
            continue;
        }
        if piece.kind == Kind::End {
            depth = depth.saturating_sub(1);
            blank = false;
        }
        if blank && !formatted.is_empty() && !matches!(pieces[..at].iter().rev().nth(1), Some(before) if opens(before)) {
            formatted.push('\n');
        }
        blank = false;
        formatted.push_str(&indent.repeat(depth));
        if opens(piece) && !holds_only_elements(&pieces[at..]) {
            let end = at + length(&pieces[at..]);
            pieces[at..end].iter().for_each(|piece| formatted.push_str(piece.text));
            at = end;
        } else {
            formatted.push_str(piece.text.trim_end());
            depth += usize::from(opens(piece));
            at += 1;
        }
        formatted.push('\n');
    }
    same(text, formatted, |text| {
        let pieces = cut(text)?.into_iter().filter(|piece| piece.kind != Kind::Space);
        Some(pieces.map(|piece| piece.text.trim_end().to_owned()).collect::<Vec<_>>())
    })
}

fn opens(piece: &Piece<'_>) -> bool {
    matches!(piece.kind, Kind::Start | Kind::StartExact)
}

/// How many pieces the element has that begins here.
fn length(pieces: &[Piece<'_>]) -> usize {
    let mut depth = 0;
    let end = pieces.iter().position(|piece| {
        depth += i32::from(opens(piece));
        depth -= i32::from(piece.kind == Kind::End);
        depth == 0
    });
    end.map_or(pieces.len(), |end| end + 1)
}

fn holds_only_elements(pieces: &[Piece<'_>]) -> bool {
    let mut depth = 0;
    let mut elements = false;
    for piece in &pieces[1..length(pieces).max(1)] {
        if depth == 0 && piece.kind == Kind::Text {
            return false;
        }
        elements |= depth == 0 && (opens(piece) || piece.kind == Kind::Other);
        depth += i32::from(opens(piece));
        depth -= i32::from(piece.kind == Kind::End);
    }
    elements && pieces[0].kind != Kind::StartExact
}

/// All of the text, in pieces.
fn cut(text: &str) -> Option<Vec<Piece<'_>>> {
    let mut reader = Reader::from_str(text);
    let mut all = Vec::new();
    let mut from = 0;
    loop {
        let event = reader.read_event().ok()?;
        let to = reader.buffer_position() as usize;
        let text = text.get(from..to)?;
        from = to;
        let kind = match event {
            Event::Eof => return Some(all),
            Event::Start(tag) => {
                let exact = tag.attributes().flatten().any(|attribute| {
                    attribute.key.as_ref() == "xml:space" && &*attribute.value == "preserve"
                });
                if exact { Kind::StartExact } else { Kind::Start }
            }
            Event::End(_) => Kind::End,
            Event::Text(_) if text.trim().is_empty() => Kind::Space,
            Event::Text(_) | Event::CData(_) | Event::GeneralRef(_) => Kind::Text,
            _ => Kind::Other,
        };
        all.push(Piece { kind, text });
    }
}

pub(crate) fn check(text: &str) -> Vec<Problem> {
    let mut reader = Reader::from_str(text);
    let mut open: Vec<(String, usize)> = Vec::new();
    loop {
        let problem = |at: usize, message: String| vec![Lines::of(text).problem(at..at, Severity::Error, message)];
        let start = reader.buffer_position() as usize;
        match reader.read_event() {
            Ok(Event::Eof) => {
                let unclosed = open.pop().map(|(name, at)| problem(at, format!("<{name}> is not closed")));
                return unclosed.unwrap_or_default();
            }
            Ok(Event::Start(tag)) => {
                if let Some(error) = tag.attributes().find_map(Result::err) {
                    return problem(start, error.to_string());
                }
                open.push((tag.name().as_ref().to_owned(), start));
            }
            Ok(Event::Empty(tag)) => {
                if let Some(error) = tag.attributes().find_map(Result::err) {
                    return problem(start, error.to_string());
                }
            }
            Ok(Event::End(_)) => {
                open.pop();
            }
            Ok(_) => {}
            Err(error) => return problem(reader.error_position() as usize, error.to_string()),
        }
    }
}
