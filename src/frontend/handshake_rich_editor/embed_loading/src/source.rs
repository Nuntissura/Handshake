//! What the text of a note names between `![[` and `]]`, or in `![](...)`.

use handshake_asset_resolver::{MediaEmbedKind, COLLECTION_REF_PREFIX};

/// One embed as the text has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmbedSource {
    /// Given by the page, and the same as long as it is the same place in the note.
    pub key: u64,
    /// `picture.png`, `Note`, `Note#Heading`, `Note#^id`, an address of the web, or what [`EmbedSource::fence`] gives.
    pub target: String,
    /// What stands behind the `|`, or the words of `![words](...)`: other words, a size (`300`, `300x200`), or both.
    pub alias_or_size: Option<String>,
}

impl EmbedSource {
    /// The text inside a fenced `handshake` block with the lines `kind:` and `item:`. None when it is not for this crate.
    pub fn fence(key: u64, text: &str) -> Option<Self> {
        let field = |name: &str| {
            text.lines().find_map(|line| {
                let (found, value) = line.split_once(':')?;
                let value = value.trim().trim_matches('"');
                (found.trim() == name && !value.is_empty()).then(|| value.to_owned())
            })
        };
        let (kind, item) = (field("kind")?, field("item")?);
        media_kind(&kind)?;
        Some(Self { key, target: format!("{kind}:{item}"), alias_or_size: None })
    }
}

fn media_kind(name: &str) -> Option<MediaEmbedKind> {
    match name {
        "picture" => Some(MediaEmbedKind::Images),
        "video" => Some(MediaEmbedKind::Video),
        "album" => Some(MediaEmbedKind::Album),
        "slideshow" => Some(MediaEmbedKind::Slideshow),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    /// A picture or video by the name of its file.
    Named(MediaEmbedKind, String),
    /// By id; several pictures come from a collection.
    Item(MediaEmbedKind, String),
    OtherFile(String),
    Note { name: String, part: Option<String> },
    Web(String),
}

const PICTURES: [&str; 8] = ["png", "jpg", "jpeg", "webp", "gif", "bmp", "svg", "avif"];
const VIDEOS: [&str; 6] = ["mp4", "webm", "mov", "mkv", "ogv", "m4v"];
const OTHERS: [&str; 12] = ["pdf", "canvas", "base", "csv", "mp3", "wav", "m4a", "flac", "ogg", "oga", "opus", "3gp"];

impl Target {
    pub fn read(target: &str) -> Self {
        let target = target.trim();
        let lower = target.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            return Self::Web(target.to_owned());
        }
        if let Some((kind, item)) = target.split_once(':').and_then(|(kind, item)| Some((media_kind(kind)?, item.trim()))) {
            let several = kind.is_sequence() && !item.contains(',');
            let prefix = if several { COLLECTION_REF_PREFIX } else { "" };
            return Self::Item(kind, format!("{prefix}{item}"));
        }
        let (name, part) = match target.split_once('#') {
            Some((name, part)) => (name.trim(), Some(part.trim().to_owned()).filter(|part| !part.is_empty())),
            None => (target, None),
        };
        let name = unescaped(name);
        let ending = name.rsplit_once('.').map(|(_, ending)| ending.to_ascii_lowercase()).unwrap_or_default();
        match ending.as_str() {
            ending if PICTURES.contains(&ending) => Self::Named(MediaEmbedKind::Images, name),
            ending if VIDEOS.contains(&ending) => Self::Named(MediaEmbedKind::Video, name),
            ending if OTHERS.contains(&ending) => Self::OtherFile(name),
            "md" => Self::Note { name: name[..name.len() - 3].to_owned(), part },
            _ => Self::Note { name, part },
        }
    }

    /// What a person calls it.
    pub fn title(&self) -> String {
        match self {
            Self::Named(_, name) | Self::OtherFile(name) => file_name(name).to_owned(),
            Self::Item(kind, _) => match kind {
                MediaEmbedKind::Images => "Picture",
                MediaEmbedKind::Video => "Video",
                MediaEmbedKind::Album => "Album",
                MediaEmbedKind::Slideshow => "Slideshow",
            }
            .to_owned(),
            Self::Note { name, part: None } => file_name(name).to_owned(),
            Self::Note { name, part: Some(part) } if part.starts_with('^') => file_name(name).to_owned(),
            Self::Note { name, part: Some(part) } => format!("{} > {}", file_name(name), part.replace('#', " > ")),
            Self::Web(address) => address.clone(),
        }
    }
}

/// How a note names a file by its name alone: shown in the note as a picture, a video or a card when it can be, else as a
/// link.
pub fn naming(name: &str) -> String {
    let is_shown = matches!(Target::read(name), Target::Named(..) | Target::OtherFile(_));
    format!("{}[[{name}]]", if is_shown { "!" } else { "" })
}

/// The last part of a path.
pub(crate) fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// `%20` and the like, as Markdown links have them.
fn unescaped(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let code = (bytes[at] == b'%')
            .then(|| text.get(at + 1..at + 3))
            .flatten()
            .filter(|code| code.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .and_then(|code| u8::from_str_radix(code, 16).ok());
        out.push(code.unwrap_or(bytes[at]));
        at += if code.is_some() { 3 } else { 1 };
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_owned())
}
