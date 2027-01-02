//! The color of a folder as the database keeps it: `#rrggbb`, `#rgb` or one of the basic names of CSS.

pub type Color = [u8; 3];

const NAMES: [(&str, Color); 18] = [
    ("black", [0, 0, 0]),
    ("silver", [0xc0, 0xc0, 0xc0]),
    ("gray", [0x80, 0x80, 0x80]),
    ("grey", [0x80, 0x80, 0x80]),
    ("white", [0xff, 0xff, 0xff]),
    ("maroon", [0x80, 0, 0]),
    ("red", [0xff, 0, 0]),
    ("purple", [0x80, 0, 0x80]),
    ("fuchsia", [0xff, 0, 0xff]),
    ("green", [0, 0x80, 0]),
    ("lime", [0, 0xff, 0]),
    ("olive", [0x80, 0x80, 0]),
    ("yellow", [0xff, 0xff, 0]),
    ("navy", [0, 0, 0x80]),
    ("blue", [0, 0, 0xff]),
    ("teal", [0, 0x80, 0x80]),
    ("aqua", [0, 0xff, 0xff]),
    ("cyan", [0, 0xff, 0xff]),
];

/// `None` for a color that is not known here; the folder is then drawn without one.
pub fn parse(text: &str) -> Option<Color> {
    let text = text.trim();
    if let Some((_, color)) = NAMES.iter().find(|(name, _)| text.eq_ignore_ascii_case(name)) {
        return Some(*color);
    }
    let digits = text.strip_prefix('#').unwrap_or(text).chars().map(|digit| digit.to_digit(16));
    let digits: Vec<u8> = digits.map(|digit| digit.map(|digit| digit as u8)).collect::<Option<_>>()?;
    match digits[..] {
        [r, g, b] => Some([r * 17, g * 17, b * 17]),
        [r, s, g, h, b, c] => Some([r * 16 + s, g * 16 + h, b * 16 + c]),
        _ => None,
    }
}

pub fn text([r, g, b]: Color) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}
