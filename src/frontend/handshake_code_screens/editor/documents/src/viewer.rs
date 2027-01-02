//! In which view a file opens.

use std::path::Path;

use handshake_code_editor_text_encoding::{Encoding, Form, SAMPLE};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Viewer {
    Text,
    /// Comma or tab separated values: a table, and the text on request.
    Table,
    Picture,
    Sound,
    Video,
    /// Every other file, byte by byte.
    Bytes,
}

impl Viewer {
    /// `start` holds the first bytes of the file.
    pub fn of(path: &Path, start: &[u8], other: Encoding) -> Self {
        let ending = path.extension().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
        match ending.as_str() {
            "png" | "jpg" | "jpeg" | "jpe" | "jfif" | "gif" | "bmp" | "ico" | "webp" | "avif" | "tif" | "tiff" => Self::Picture,
            "mp3" | "wav" | "ogg" | "oga" | "flac" | "m4a" | "aac" | "opus" => Self::Sound,
            "mp4" | "webm" | "mkv" | "mov" | "m4v" | "avi" => Self::Video,
            _ if Form::candidates(&start[..start.len().min(SAMPLE)], other).is_empty() => Self::Bytes,
            "csv" | "tsv" | "tab" => Self::Table,
            _ => Self::Text,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Text => "Text",
            Self::Table => "Table",
            Self::Picture => "Picture",
            Self::Sound => "Sound",
            Self::Video => "Video",
            Self::Bytes => "Bytes",
        }
    }
}

/// How many bytes a line of [`byte_line`] shows.
pub const BYTES_PER_LINE: usize = 16;

/// One line of a file byte by byte: its place, the bytes as numbers and as letters.
pub fn byte_line(at: u64, bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut line = format!("{at:08X}  ");
    for index in 0..BYTES_PER_LINE {
        let _ = match bytes.get(index) {
            Some(byte) => write!(line, "{byte:02X} "),
            None => write!(line, "   "),
        };
        if index + 1 == BYTES_PER_LINE / 2 {
            line.push(' ');
        }
    }
    line.push(' ');
    line.extend(bytes.iter().take(BYTES_PER_LINE).map(|byte| match byte {
        0x20..=0x7E => char::from(*byte),
        _ => '.',
    }));
    line
}
