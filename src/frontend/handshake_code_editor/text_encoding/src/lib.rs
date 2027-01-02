//! How the bytes of a text file are read, and written back without a change.

mod dos;

use encoding_rs::{
    Decoder, DecoderResult, Encoding as WebTable, BIG5, EUC_JP, EUC_KR, GB18030, GBK, IBM866, ISO_8859_10, ISO_8859_13,
    ISO_8859_14, ISO_8859_15, ISO_8859_16, ISO_8859_2, ISO_8859_3, ISO_8859_4, ISO_8859_5, ISO_8859_6, ISO_8859_7,
    ISO_8859_8, KOI8_R, KOI8_U, MACINTOSH, REPLACEMENT, SHIFT_JIS, UTF_16BE, UTF_16LE, UTF_8, WINDOWS_1250,
    WINDOWS_1251, WINDOWS_1252, WINDOWS_1253, WINDOWS_1254, WINDOWS_1255, WINDOWS_1256, WINDOWS_1257, WINDOWS_1258,
    WINDOWS_874, X_MAC_CYRILLIC,
};

use crate::dos::{Page, IBM437, IBM850, IBM852};

/// The bytes of a file that tell whether it is text.
pub const SAMPLE: usize = 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Table {
    Web(&'static WebTable),
    Dos(&'static Page),
}

/// The default is Windows-1252, which gives every byte a letter: for a file that is not Unicode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Encoding(Table);

impl Default for Encoding {
    fn default() -> Self {
        Self(Table::Web(WINDOWS_1252))
    }
}

impl Encoding {
    pub const UTF_8: Self = Self(Table::Web(UTF_8));
    const UTF_16LE: Self = Self(Table::Web(UTF_16LE));
    const UTF_16BE: Self = Self(Table::Web(UTF_16BE));

    /// The encodings to choose from.
    pub fn all() -> impl Iterator<Item = Self> {
        let web = [
            UTF_8, UTF_16LE, UTF_16BE, WINDOWS_1252, ISO_8859_15, MACINTOSH, WINDOWS_1250, ISO_8859_2, ISO_8859_16,
            WINDOWS_1257, ISO_8859_4, ISO_8859_13, ISO_8859_10, ISO_8859_14, ISO_8859_3, WINDOWS_1254, WINDOWS_1251,
            ISO_8859_5, KOI8_R, KOI8_U, IBM866, X_MAC_CYRILLIC, WINDOWS_1253, ISO_8859_7, WINDOWS_1255, ISO_8859_8,
            WINDOWS_1256, ISO_8859_6, WINDOWS_1258, WINDOWS_874, GBK, GB18030, BIG5, SHIFT_JIS, EUC_JP, EUC_KR,
        ];
        let dos = [&IBM437, &IBM850, &IBM852];
        web.into_iter().map(Table::Web).chain(dos.into_iter().map(Table::Dos)).map(Self)
    }

    /// By any of the names that the web knows, such as `utf-8`, `latin1` or `windows-1252`, or a code page of DOS such
    /// as `cp850`.
    pub fn by_name(name: &str) -> Option<Self> {
        let web = WebTable::for_label(name.as_bytes()).filter(|table| *table != REPLACEMENT).map(Table::Web);
        web.or_else(|| Page::by_name(name).map(Table::Dos)).map(Self)
    }

    pub fn name(self) -> &'static str {
        match self.0 {
            Table::Web(table) => table.name(),
            Table::Dos(page) => page.name,
        }
    }

    fn mark(self) -> &'static [u8] {
        if self == Self::UTF_8 {
            &[0xEF, 0xBB, 0xBF]
        } else if self == Self::UTF_16LE {
            &[0xFF, 0xFE]
        } else if self == Self::UTF_16BE {
            &[0xFE, 0xFF]
        } else {
            &[]
        }
    }
}

/// How a text stands in its file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Form {
    pub encoding: Encoding,
    /// The file starts with a byte order mark. The text never has it.
    pub mark: bool,
}

/// UTF-16 without a mark: most text has a zero in every second byte.
fn unmarked_utf_16(sample: &[u8]) -> Option<Encoding> {
    let zeros = |from: usize| sample.iter().skip(from).step_by(2).filter(|byte| **byte == 0).count();
    let (even, odd) = (zeros(0), zeros(1));
    let most = |zeros: usize| zeros * 4 >= sample.len();
    match (even, odd) {
        (0, odd) if odd > 0 && most(odd) => Some(Encoding::UTF_16LE),
        (even, 0) if even > 0 && most(even) => Some(Encoding::UTF_16BE),
        _ => None,
    }
}

impl Form {
    /// The forms that a file with this start can have, the likely one first. `other` is for text that is not
    /// Unicode. Empty for a file that is not text.
    pub fn candidates(start: &[u8], other: Encoding) -> Vec<Self> {
        for encoding in [Encoding::UTF_8, Encoding::UTF_16LE, Encoding::UTF_16BE] {
            if start.starts_with(encoding.mark()) {
                return vec![Self { encoding, mark: true }];
            }
        }
        let plain = |encoding| Self { encoding, mark: false };
        let sample = &start[..start.len().min(SAMPLE)];
        if sample.contains(&0) {
            unmarked_utf_16(sample).map(plain).into_iter().collect()
        } else if other == Encoding::UTF_8 {
            vec![plain(other)]
        } else {
            // Only the whole text can tell UTF-8 from another encoding.
            vec![plain(Encoding::UTF_8), plain(other)]
        }
    }
}

enum Decoding {
    Web(Decoder),
    Dos(&'static Page),
}

/// Reads a text piece by piece.
pub struct Reader {
    decoding: Decoding,
    /// The bytes of the mark that are still to be passed over.
    skip: usize,
}

impl Reader {
    pub fn new(form: Form) -> Self {
        let skip = if form.mark { form.encoding.mark().len() } else { 0 };
        let decoding = match form.encoding.0 {
            Table::Web(table) => Decoding::Web(table.new_decoder_without_bom_handling()),
            Table::Dos(page) => Decoding::Dos(page),
        };
        Self { decoding, skip }
    }

    /// Adds the text of the next bytes to `text`. False when they are not text in this encoding.
    pub fn read(&mut self, bytes: &[u8], last: bool, text: &mut String) -> bool {
        let skip = self.skip.min(bytes.len());
        self.skip -= skip;
        let bytes = &bytes[skip..];
        let decoder = match &mut self.decoding {
            Decoding::Web(decoder) => decoder,
            Decoding::Dos(page) => {
                page.read(bytes, text);
                return true;
            }
        };
        let Some(room) = decoder.max_utf8_buffer_length_without_replacement(bytes.len()) else { return false };
        text.reserve(room);
        matches!(decoder.decode_to_string_without_replacement(bytes, text, last).0, DecoderResult::InputEmpty)
    }
}

/// The text of a file without its byte order mark; `None` when it is not text. `other` is for text that is not
/// Unicode.
pub fn decode(bytes: &[u8], other: Encoding) -> Option<(String, Form)> {
    Form::candidates(bytes, other).into_iter().find_map(|form| Some((decode_as(bytes, form)?, form)))
}

/// The text in this form; `None` when it does not have this form.
pub fn decode_as(bytes: &[u8], form: Form) -> Option<String> {
    if form.mark && !bytes.starts_with(form.encoding.mark()) {
        return None;
    }
    let mut text = String::new();
    Reader::new(form).read(bytes, true, &mut text).then_some(text)
}

/// The bytes of a file with this text. The error is the first letter that the encoding does not have.
pub fn encode(text: &str, form: Form) -> Result<Vec<u8>, char> {
    let mut bytes = if form.mark { form.encoding.mark().to_vec() } else { Vec::new() };
    match form.encoding.0 {
        Table::Web(table) if table == UTF_16LE => bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes)),
        Table::Web(table) if table == UTF_16BE => bytes.extend(text.encode_utf16().flat_map(u16::to_be_bytes)),
        Table::Web(table) => {
            let (own, _, missing) = table.encode(text);
            if missing {
                let lost = |ch: &char| table.encode(ch.encode_utf8(&mut [0; 4])).2;
                return Err(text.chars().find(lost).unwrap_or(char::REPLACEMENT_CHARACTER));
            }
            bytes.extend_from_slice(&own);
        }
        Table::Dos(page) => page.write(text, &mut bytes)?,
    }
    Ok(bytes)
}
