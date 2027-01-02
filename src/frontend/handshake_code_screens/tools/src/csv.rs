//! A CSV file as a table. Sorting and filtering change only what is shown; editing a cell changes only its bytes.

use std::borrow::Cow;
use std::path::Path;
use std::rc::Rc;
use std::sync::{mpsc, Arc};

use handshake_code_documents::{FileId, OpenFiles};
use handshake_code_editor_csv_table::{delimiter_of, Filter, Order, Table, View};
use handshake_page_view::{Act, Actor, Block, Choice, Field, Head, Look, Page, Table as Cells, Words};
use handshake_shell_part::PartWaker;

use crate::wake::Wake;

/// Shown for a line break within a cell.
const BREAK: &str = "\u{23ce}";
const CELLS: &str = "csv-table.cells";
const FILTER: &str = "csv-table.filter";
const COLUMN: &str = "csv-table.column";
const DELIMITER: &str = "csv-table.delimiter";
const HEADER: &str = "csv-table.header";
const STATUS: &str = "csv-table.status";

const DELIMITERS: [(char, &str); 4] = [(',', "Comma"), (';', "Semicolon"), ('\t', "Tab"), ('|', "Bar")];

/// A table and the rows to show. Made on another thread, because a large file takes a while.
type Made = Result<(Arc<Table>, Vec<usize>), String>;

pub struct CsvPage {
    files: OpenFiles,
    file: FileId,
    wake: Wake,
    /// The revision of the text of `table`, or of the one that is being made.
    revision: Option<u64>,
    delimiter: Option<char>,
    view: View,
    table: Option<Arc<Table>>,
    /// The numbers of the shown rows in the table, without the row with the names of the columns.
    rows: Rc<Vec<usize>>,
    making: Option<mpsc::Receiver<Made>>,
    error: Option<String>,
}

impl CsvPage {
    /// An open file. Its text, its undo and its saving stay where they are.
    pub fn new(files: OpenFiles, file: FileId) -> Self {
        Self {
            files,
            file,
            wake: Wake::default(),
            revision: None,
            delimiter: None,
            view: View { header: true, ..View::default() },
            table: None,
            rows: Rc::default(),
            making: None,
            error: None,
        }
    }

    /// Reads the text when it is another one, and chooses the rows again.
    fn make(&mut self) {
        let Some(text) = self.files.text(self.file) else { return };
        // While a table is being made, `table` is still the one before it.
        let is_known = self.revision == Some(text.revision()) && self.making.is_none();
        let known = self.table.clone().filter(|table| is_known && self.delimiter == Some(table.delimiter()));
        let (own, revision) = match &known {
            Some(_) => (String::new(), text.revision()),
            None => {
                let (own, revision) = text.text();
                (own.to_string(), revision)
            }
        };
        let delimiter = match self.delimiter {
            Some(delimiter) => delimiter,
            None => delimiter_of(&self.extension(), &own),
        };
        self.delimiter = Some(delimiter);
        self.revision = Some(revision);
        let (view, wake) = (self.view.clone(), self.wake.clone());
        let (send, made) = mpsc::channel();
        let started = std::thread::Builder::new().name("csv-table".to_owned()).spawn(move || {
            let table = known.map_or_else(|| Table::read(own, delimiter).map(Arc::new), Ok);
            let _ = send.send(table.map(|table| {
                let rows = view.rows(&table);
                (table, rows)
            }));
            wake.wake();
        });
        match started {
            Ok(_) => self.making = Some(made),
            Err(error) => self.error = Some(format!("The table cannot be made: {error}")),
        }
    }

    /// Such as `csv` or `tsv`.
    fn extension(&self) -> String {
        let path = self.files.file(self.file).and_then(|file| file.path);
        let ending = path.as_deref().and_then(Path::extension);
        ending.map_or_else(String::new, |ending| ending.to_string_lossy().into_owned())
    }

    fn filter(&self) -> (Option<usize>, &str) {
        self.view.filters.first().map_or((None, ""), |filter| (filter.column, filter.text.as_str()))
    }

    fn set_filter(&mut self, column: Option<usize>, text: String) {
        self.view.filters = vec![Filter { column, text }];
        self.make();
    }

    fn head(&self, table: &Table, column: usize) -> String {
        let name = if self.view.header { table.value(0, column) } else { Default::default() };
        if name.trim().is_empty() { format!("Column {}", column + 1) } else { name.into_owned() }
    }

    fn edit(&mut self, row: usize, column: usize, new: &str, by: Actor) -> Result<(), String> {
        let (Some(table), Some(&row)) = (self.table.clone(), self.rows.get(row)) else { return Ok(()) };
        const CHANGED: &str = "The file changed just now. Try again.";
        let (Some(text), Some(revision)) = (self.files.text(self.file), self.revision) else { return Ok(()) };
        if self.making.is_some() || revision != text.revision() {
            return Err(CHANGED.to_owned());
        }
        let old = table.value(row, column);
        if on_one_line(&old) == new {
            return Ok(());
        }
        // In a cell with line breaks the sign for one is a line break again, of the kind that the cell has.
        let new = if on_one_line(&old) == old {
            new.to_owned()
        } else {
            new.replace(BREAK, if old.contains("\r\n") { "\r\n" } else { "\n" })
        };
        if let Some((edit, after)) = table.edit(row, column, &new)? {
            let edits = [(edit.range, edit.new)];
            self.revision = Some(text.change(by, "Edit a cell", revision, &edits).map_err(|_| CHANGED)?);
            // The row stays where it is until the person sorts or filters again.
            self.table = Some(Arc::new(after));
        }
        Ok(())
    }

    fn status(&self, table: &Table) -> Words {
        if let Some(error) = &self.error {
            return Words::new(error.clone(), Look::Bad);
        }
        let all = table.row_count() - usize::from(self.view.header && table.row_count() > 0);
        let shown = if self.rows.len() == all { String::new() } else { format!("{} of ", self.rows.len()) };
        let mut text = format!("{shown}{all} rows, {} columns.", table.column_count());
        let mut uneven = table.uneven_rows();
        if let Some(first) = uneven.next() {
            let count = uneven.count() + 1;
            text += &format!(" Rows with another number of cells: {count}, the first is row {}.", first + 1);
        }
        Words::new(text, Look::Quiet)
    }
}

/// A cell on the one line that the table has for it, with [`BREAK`] for a line break. A cell that has that sign of its own
/// stays as it is.
fn on_one_line(cell: &str) -> Cow<'_, str> {
    if cell.contains('\n') && !cell.contains(BREAK) {
        Cow::Owned(cell.replace("\r\n", "\n").replace('\n', BREAK))
    } else {
        Cow::Borrowed(cell)
    }
}

impl Page for CsvPage {
    fn started(&mut self, waker: PartWaker) {
        self.wake.set(waker);
        self.make();
    }

    fn blocks(&self) -> Vec<Block> {
        let Some(table) = self.table.clone() else {
            let words = match &self.error {
                Some(error) => Words::new(error.clone(), Look::Bad),
                None => Words::new("Reading the table.", Look::Busy),
            };
            return vec![Block::Message { id: STATUS.to_owned(), words }];
        };
        let names: Vec<String> = (0..table.column_count()).map(|column| self.head(&table, column)).collect();
        let (column, text) = self.filter();
        let chosen = self.delimiter.and_then(|own| DELIMITERS.iter().position(|(delimiter, _)| *delimiter == own));
        let mut delimiters: Vec<String> = DELIMITERS.iter().map(|(_, name)| (*name).to_owned()).collect();
        if let (None, Some(own)) = (chosen, self.delimiter) {
            delimiters.push(own.to_string());
        }
        let status = self.status(&table);
        let order = self.view.order;
        let sorted = |column| order.filter(|order| order.column == column).map(|order| !order.descending);
        let heads = names.iter().enumerate().map(|(column, name)| Head { label: name.clone(), sorted: sorted(column) });
        let heads = heads.collect();
        let rows = Rc::clone(&self.rows);
        vec![
            Block::Field(Field {
                id: FILTER.to_owned(),
                name: "Show rows with".to_owned(),
                value: text.to_owned(),
                hint: "Show only rows with this text".to_owned(),
                error: None,
            }),
            Block::Choice(Choice {
                id: COLUMN.to_owned(),
                name: "In".to_owned(),
                options: std::iter::once("every column".to_owned()).chain(names).collect(),
                chosen: column.map_or(0, |column| column + 1),
            }),
            Block::Choice(Choice {
                id: DELIMITER.to_owned(),
                name: "Columns are divided by".to_owned(),
                chosen: chosen.unwrap_or(DELIMITERS.len()),
                options: delimiters,
            }),
            Block::Switch {
                id: HEADER.to_owned(),
                name: "The first row has the names of the columns".to_owned(),
                on: self.view.header,
            },
            Block::Message { id: STATUS.to_owned(), words: status },
            Block::Table(Cells {
                id: CELLS.to_owned(),
                name: "Cells".to_owned(),
                heads,
                rows: rows.len(),
                selected: None,
                shown: 0,
                edits: true,
                cell: Rc::new(move |row, column| {
                    rows.get(row).map_or_else(String::new, |row| on_one_line(&table.value(*row, column)).into_owned())
                }),
            }),
        ]
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        match act {
            Act::Type(id, text) if id == FILTER => self.set_filter(self.filter().0, text),
            Act::Choose(id, number) if id == COLUMN => {
                let text = self.filter().1.to_owned();
                self.set_filter(number.checked_sub(1), text);
            }
            Act::Choose(id, number) if id == DELIMITER => {
                if let Some((delimiter, _)) = DELIMITERS.get(number) {
                    self.delimiter = Some(*delimiter);
                    self.view.order = None;
                    self.view.filters.clear();
                    self.make();
                }
            }
            Act::Switch(id, on) if id == HEADER => {
                self.view.header = on;
                self.make();
            }
            // Up, down, and then the order of the file again.
            Act::Sort(id, column) if id == CELLS => {
                self.view.order = match self.view.order.filter(|order| order.column == column) {
                    None => Some(Order { column, descending: false }),
                    Some(order) if !order.descending => Some(Order { column, descending: true }),
                    Some(_) => None,
                };
                self.make();
            }
            Act::Edit(id, row, column, text) if id == CELLS => return self.edit(row, column, &text, by),
            _ => {}
        }
        Ok(())
    }

    fn update(&mut self) {
        if let Some(made) = self.making.take() {
            match made.try_recv() {
                Ok(Ok((table, rows))) => {
                    let first = usize::from(self.view.header && table.row_count() > 0);
                    self.rows = Rc::new(rows[first..].to_vec());
                    self.table = Some(table);
                    self.error = None;
                }
                Ok(Err(error)) => self.error = Some(error),
                Err(mpsc::TryRecvError::Empty) => self.making = Some(made),
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.error = Some("The table could not be made because of a fault.".to_owned());
                }
            }
        }
        // Read again, edited in another view, or put back by undo.
        if self.files.text(self.file).is_some_and(|text| Some(text.revision()) != self.revision) {
            self.make();
        }
    }
}
