//! Saving from the keyboard and the buttons, and what formats the text then and while it is edited.

use std::rc::Rc;
use std::sync::Arc;

use handshake_code_documents::{Actor, FileId, Outside};
use handshake_shell_part::PartContext;
use handshake_text_pane::{actor, TextPane};
use handshake_text_view_session::Language;

use super::TextPart;
use crate::choose::Purpose;
use crate::format::FormatChoice;

impl TextPart {
    pub(super) fn save(&mut self, formats: bool, by: Actor) {
        let Some(id) = self.files.front() else { return };
        if self.files.file(id).is_some_and(|file| file.path.is_none()) {
            return self.save_as(id, by);
        }
        self.store(id, formats, by);
        if self.files.file(id).is_some_and(|file| file.outside == Some(Outside::Changed)) {
            self.ask();
        }
    }

    /// Asks the person where it is saved.
    pub(super) fn save_as(&mut self, id: FileId, by: Actor) {
        let asked = if by == Actor::Model {
            Err("Only the person at this computer chooses where a file is saved.".to_owned())
        } else {
            let name = self.files.file(id).map_or_else(String::new, |file| file.name);
            self.chooser.ask(Purpose::Save(id, by), &name)
        };
        self.shown.borrow_mut().refused = asked.err();
    }

    /// Writes a file that has a place, after formatting it if the person chose so. What goes wrong is told beside it.
    pub(super) fn store(&mut self, id: FileId, formats: bool, by: Actor) {
        let text = self.files.text(id).filter(|_| formats);
        let asks = self.files.file(id).is_some_and(|file| file.outside.is_some());
        if let (Some(format), Some(text), false) = (&self.format, text, asks) {
            let chosen = self.formatting(text.language());
            if chosen.on_save || !chosen.actions_on_save.is_empty() {
                let (files, shown, waiting) = (self.files.clone(), Rc::clone(&self.shown), Rc::clone(&self.formatting));
                let waker = self.waker.clone();
                waiting.set(waiting.get() + 1);
                let then = move || {
                    waiting.set(waiting.get() - 1);
                    // It may have been closed meanwhile.
                    if files.file(id).is_some() {
                        shown.borrow_mut().refused = files.save(id, by).err();
                    }
                    if let Some(waker) = waker {
                        waker.wake();
                    }
                };
                return format.before_save(&text, chosen.on_save, chosen.actions_on_save, by, Box::new(then));
            }
        }
        self.shown.borrow_mut().refused = self.files.save(id, by).err();
    }

    fn formatting(&self, language: &'static Language) -> FormatChoice {
        let chosen = self.choices.as_ref().map(|choices| choices.formatting(language));
        match chosen {
            Some(Ok(chosen)) => chosen,
            Some(Err(why)) => {
                self.shown.borrow_mut().refused = Some(why);
                FormatChoice::default()
            }
            None => FormatChoice::default(),
        }
    }

    /// Lets the text in front take an input or a command, and formats what was pasted or typed if the person chose so.
    pub(super) fn edit<R>(
        &mut self,
        context: &mut PartContext<'_>,
        work: impl FnOnce(&mut TextPane, &mut PartContext<'_>) -> R,
    ) -> Option<R> {
        let by = actor(context.origin);
        let pane = self.pane()?;
        let document = Arc::clone(pane.view().document());
        let (before, revision) = document.text();
        let selected = pane.view().selections().cursors.primary().range();
        let (start, removed) = (selected.start, selected.len());
        let result = work(pane, context);
        let (end, is_one) = (pane.view().caret(), pane.view().selections().cursors.cursors().len() == 1);
        self.tell_cursors();
        let (text, now) = document.text();
        // With several cursors nobody can say what belongs together.
        if let (Some(format), true, true) = (&self.format, now != revision && is_one, end > start) {
            // What closes by itself behind the cursor is new too.
            let added = (text.len_bytes() + removed).saturating_sub(before.len_bytes());
            let chosen = self.formatting(document.language());
            let put = text.byte_slice_to_string(start..end);
            // A new line comes with its indent.
            let is_typed = put.chars().count() == 1 || (put.starts_with(['\r', '\n']) && put.trim().is_empty());
            if added < end - start {
                // The cursor only moved on, and something else changed.
            } else if is_typed {
                let typed = if put.trim().is_empty() && put.contains('\n') { Some('\n') } else { put.chars().next() };
                if let Some(typed) = typed.filter(|_| chosen.on_type) {
                    format.typed(&document, end, typed, by);
                }
            } else if chosen.on_paste {
                format.pasted(&document, start..end, by);
            }
        }
        Some(result)
    }
}
