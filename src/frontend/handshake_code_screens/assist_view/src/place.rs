//! One view of a text, as the snippets need it.

use std::ops::Range;
use std::path::PathBuf;

use handshake_code_assist::{Actor, Editor};
use handshake_settings_catalogue::language_name;
use handshake_text_view_session::{Cursor, Eol, TextView};

use crate::help::CodeHelp;

pub struct Place<'a> {
    pub view: &'a mut TextView,
    pub help: &'a CodeHelp,
    /// The revisions that were made here.
    pub own: &'a mut Vec<u64>,
}

impl Editor for Place<'_> {
    fn file(&self) -> Option<PathBuf> {
        self.view.document().path()
    }

    fn folder(&self) -> Option<PathBuf> {
        self.help.folder_of(&self.file()?)
    }

    fn language(&self, _at: usize) -> String {
        language_name(self.view.document().language()).to_owned()
    }

    fn is_quiet(&self, at: usize) -> bool {
        self.view.document().quiet_parts(at..at).iter().any(|part| part.carets.contains(&at))
    }

    fn text(&self, range: Range<usize>) -> String {
        self.view.document().text().0.byte_slice_to_string(range)
    }

    fn line(&self, at: usize) -> (usize, Range<usize>) {
        let (text, _) = self.view.document().text();
        let line = text.byte_to_line(at).unwrap_or_default();
        let start = text.line_to_byte(line).unwrap_or_default();
        let end = text.line_to_byte(line + 1).unwrap_or(text.len_bytes());
        let own = text.byte_slice_to_string(start..end);
        (line, start..start + own.trim_end_matches(['\n', '\r']).len())
    }

    fn selections(&self) -> Vec<Range<usize>> {
        let mut selections: Vec<Range<usize>> =
            self.view.selections().cursors.cursors().iter().map(Cursor::range).collect();
        selections.sort_by_key(|range| range.start);
        selections
    }

    fn select(&mut self, selections: Vec<Range<usize>>) {
        let cursors = selections.into_iter().map(|range| Cursor::selection(range.start, range.end)).collect();
        self.view.set_selections(cursors);
    }

    fn edit(&mut self, edits: Vec<(Range<usize>, String)>, by: Actor) -> Result<(), String> {
        if self.view.is_read_only() {
            return Err("This text can only be read.".to_owned());
        }
        let document = self.view.document();
        let revision = document.revision();
        let made = document.change(by, "Insert", revision, &edits);
        self.own.push(made.map_err(|_| "The text changed just now. Try again.".to_owned())?);
        Ok(())
    }

    fn layout(&self) -> (String, String) {
        let document = self.view.document();
        let indent = document.indent();
        let step = if indent.spaces { " ".repeat(indent.width.max(1)) } else { "\t".to_owned() };
        (step, if document.eol() == Eol::Crlf { "\r\n" } else { "\n" }.to_owned())
    }

    fn comment_signs(&self, _at: usize) -> (String, Option<(String, String)>) {
        let comments = self.view.document().language().comments;
        let line = comments.line.first().copied().unwrap_or_default().to_owned();
        (line, comments.block.map(|(start, end)| (start.to_owned(), end.to_owned())))
    }

    fn clipboard(&self) -> Option<String> {
        self.help.clipboard()
    }
}
