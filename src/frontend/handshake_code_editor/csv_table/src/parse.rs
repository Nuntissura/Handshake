//! Where the cells of a text are, and how a value is written in one.

use std::borrow::Cow;

/// The rows that are looked at to find the delimiter.
const LOOKED_AT: usize = 20;
const BOM: &str = "\u{feff}";

/// The end of the quoted cell that starts at `start`; `None` when its quotes do not close right before a
/// delimiter or the end of the row. Such a cell is read as plain text, so one wrong quote spoils one cell.
fn quoted_end(bytes: &[u8], start: usize, delimiter: u8) -> Option<usize> {
    let mut at = start + 1;
    loop {
        at += bytes[at..].iter().position(|byte| *byte == b'"')? + 1;
        if bytes.get(at) != Some(&b'"') {
            break;
        }
        at += 1;
    }
    let rest = &bytes[at..];
    let closes = rest.is_empty() || rest[0] == delimiter || rest[0] == b'\n' || rest.starts_with(b"\r\n");
    closes.then_some(at)
}

/// The cells, and the number of cells before each row and after the last one. An empty line is a row with one
/// empty cell; the line break at the end of the text starts no row.
pub(crate) fn cells(text: &str, delimiter: char) -> (Vec<(u32, u32)>, Vec<u32>) {
    let (bytes, delimiter) = (text.as_bytes(), delimiter as u8);
    let (mut cells, mut rows) = (Vec::new(), vec![0]);
    let mut at = if text.starts_with(BOM) { BOM.len() } else { 0 };
    while at < bytes.len() {
        loop {
            let quoted = if bytes.get(at) == Some(&b'"') { quoted_end(bytes, at, delimiter) } else { None };
            let end = quoted.unwrap_or_else(|| {
                let rest = bytes[at..].iter().position(|byte| *byte == delimiter || *byte == b'\n');
                let end = rest.map_or(bytes.len(), |rest| at + rest);
                let windows = bytes.get(end) == Some(&b'\n') && end > at && bytes[end - 1] == b'\r';
                end - usize::from(windows)
            });
            cells.push((at as u32, end as u32));
            at = end;
            if bytes.get(at) != Some(&delimiter) {
                break;
            }
            at += 1;
        }
        rows.push(cells.len() as u32);
        at += usize::from(bytes.get(at) == Some(&b'\r'));
        at += usize::from(bytes.get(at) == Some(&b'\n'));
    }
    (cells, rows)
}

/// The cell has quotes around it that belong to the format. Cells come from [`cells`], where quotes that do not
/// close make a plain cell.
pub(crate) fn is_quoted(cell: &str) -> bool {
    cell.len() > 1 && cell.starts_with('"') && quoted_end(cell.as_bytes(), 0, b'\n') == Some(cell.len())
}

pub(crate) fn value(cell: &str) -> Cow<'_, str> {
    if !is_quoted(cell) {
        return Cow::Borrowed(cell);
    }
    let inside = &cell[1..cell.len() - 1];
    if inside.contains('"') { Cow::Owned(inside.replace("\"\"", "\"")) } else { Cow::Borrowed(inside) }
}

/// Quotes are written when the cell had them or the value needs them. Spaces at an end need them for the
/// programs that leave such spaces out.
pub(crate) fn written(value: &str, delimiter: char, quoted: bool) -> String {
    let needs = value.contains([delimiter, '"', '\n', '\r']) || value.starts_with(' ') || value.ends_with(' ');
    if quoted || needs { format!("\"{}\"", value.replace('"', "\"\"")) } else { value.to_owned() }
}

/// The delimiter that gives the first rows the same number of cells, and the most of them.
pub(crate) fn guess(text: &str) -> char {
    // Whole rows only, and a limit for a text without line breaks.
    let mut end = text.match_indices('\n').nth(LOOKED_AT - 1).map_or(text.len(), |(at, _)| at).min(64 * 1024);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let score = |delimiter: char| {
        let (_, rows) = cells(&text[..end], delimiter);
        let first = rows.get(1).copied().unwrap_or(0);
        let same = rows.windows(2).filter(|row| row[1] - row[0] == first).count();
        (first > 1).then(|| (same * 100 / (rows.len() - 1), first))
    };
    [',', ';', '\t', '|']
        .into_iter()
        .filter_map(|delimiter| Some((score(delimiter)?, delimiter)))
        .reduce(|best, next| if next.0 > best.0 { next } else { best })
        .map_or(',', |(_, delimiter)| delimiter)
}
