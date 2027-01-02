//! How large a picture is shown.

/// The size that the author wrote behind a picture.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Asked {
    pub width: Option<f32>,
    pub height: Option<f32>,
}

/// Before the size of a picture is known.
const UNKNOWN: (f32, f32) = (320.0, 180.0);

/// The text behind a picture: `300`, `300x200`, or words with a size after the last `|`. Gives the words and the size.
pub fn asked_size(text: &str) -> (Option<&str>, Asked) {
    let words = |text: &'_ str| !text.trim().is_empty();
    let (before, last) = text.rsplit_once('|').unwrap_or(("", text));
    match parse(last.trim()) {
        Some(asked) => (Some(before.trim()).filter(|text| words(text)), asked),
        None => (Some(text.trim()).filter(|text| words(text)), Asked::default()),
    }
}

fn parse(text: &str) -> Option<Asked> {
    let number = |text: &str| {
        let digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
        text.parse::<f32>().ok().filter(|number| digits && *number > 0.0)
    };
    match text.split_once('x') {
        Some((width, height)) => Some(Asked { width: Some(number(width)?), height: Some(number(height)?) }),
        None => Some(Asked { width: Some(number(text)?), height: None }),
    }
}

/// The size on the screen: as asked, else its own, and never wider or higher than `room`.
pub fn fit(own: Option<(u32, u32)>, asked: Asked, room: (f32, f32)) -> (f32, f32) {
    let (own_width, own_height) = match own {
        Some((width, height)) if width > 0 && height > 0 => (width as f32, height as f32),
        _ => UNKNOWN,
    };
    let width = asked.width.unwrap_or(own_width);
    let height = asked.height.unwrap_or(width * own_height / own_width);
    let smaller = (room.0.max(1.0) / width).min(room.1.max(1.0) / height).min(1.0);
    ((width * smaller).max(1.0), (height * smaller).max(1.0))
}
