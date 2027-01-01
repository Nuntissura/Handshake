use std::ops::Range;

/// The expression in a line of code whose value a person wants to see when the mouse is at `column`: `point.x` when it is
/// on the `x`, and `point` when it is on the `point`. Columns are bytes.
pub fn expression_at(line: &str, column: usize) -> Option<(Range<usize>, &str)> {
    let word = |character: char| character.is_alphanumeric() || character == '_' || character == '$';
    let at = line.get(column..)?;
    if !at.starts_with(word) {
        return None;
    }
    let end = column + at.find(|character| !word(character)).unwrap_or(at.len());
    let mut start = line[..end].rfind(|character| !word(character)).map_or(0, |index| {
        index + line[index..].chars().next().map_or(1, char::len_utf8)
    });
    // Back over `a.b`, `a::b` and `a->b`.
    while let Some(before) = ["->", "::", "."].iter().find_map(|link| line[..start].strip_suffix(link)) {
        let name = before.trim_end_matches(word).len();
        if name == before.len() {
            break;
        }
        start = name;
    }
    // A number has no value to show.
    (!line[start..end].starts_with(|first: char| first.is_ascii_digit())).then(|| (start..end, &line[start..end]))
}
