//! Any other file, byte by byte. Only the lines in view are read.

use std::cell::RefCell;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::rc::Rc;

use handshake_code_documents::viewer::{byte_line, BYTES_PER_LINE};
use handshake_page_view::{Act, Actor, Block, List, Look, Page, Row, Words};

/// How much is read at once.
const BLOCK: u64 = 64 * 1024;

struct Reader {
    file: File,
    /// Where `block` begins.
    at: u64,
    block: Vec<u8>,
}

impl Reader {
    fn line(&mut self, number: usize) -> std::io::Result<String> {
        let at = number as u64 * BYTES_PER_LINE as u64;
        let start = at / BLOCK * BLOCK;
        if self.at != start || self.block.is_empty() {
            self.block.clear();
            self.file.seek(SeekFrom::Start(start))?;
            (&mut self.file).take(BLOCK).read_to_end(&mut self.block)?;
            self.at = start;
        }
        let from = ((at - start) as usize).min(self.block.len());
        let to = (from + BYTES_PER_LINE).min(self.block.len());
        Ok(byte_line(at, &self.block[from..to]))
    }
}

pub(crate) struct BytesPage {
    opened: Result<(Rc<RefCell<Reader>>, u64), String>,
}

impl BytesPage {
    pub fn open(path: &Path) -> Self {
        let open = || -> std::io::Result<_> {
            let file = File::open(path)?;
            let length = file.metadata()?.len();
            Ok((Rc::new(RefCell::new(Reader { file, at: 0, block: Vec::new() })), length))
        };
        Self { opened: open().map_err(|error| error.to_string()) }
    }
}

impl Page for BytesPage {
    fn blocks(&self) -> Vec<Block> {
        let (reader, length) = match &self.opened {
            Ok(opened) => opened,
            Err(why) => return vec![Block::Text(Words::new(format!("The file cannot be read: {why}"), Look::Bad))],
        };
        let reader = Rc::clone(reader);
        let row = move |number: usize| {
            let words = match reader.borrow_mut().line(number) {
                Ok(line) => Words::new(line, Look::Code),
                Err(error) => Words::new(error.to_string(), Look::Bad),
            };
            Row { words: vec![words], ..Row::default() }
        };
        vec![
            Block::Text(Words::new(format!("This file is not text. It has {length} bytes."), Look::Quiet)),
            Block::List(List {
                id: "text.view.bytes".to_owned(),
                name: "Bytes of the file".to_owned(),
                rows: usize::try_from(length.div_ceil(BYTES_PER_LINE as u64)).unwrap_or(usize::MAX),
                selected: None,
                shown: 0,
                field: None,
                row: Rc::new(row),
            }),
        ]
    }

    fn act(&mut self, _: Act, _: Actor) -> Result<(), String> {
        // There is nothing to choose: the rows are only read.
        Ok(())
    }
}
