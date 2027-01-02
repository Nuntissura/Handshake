//! What the shortcuts and menus run here.

use handshake_page_view::Actor;
use handshake_shell_part::shortcuts::Command;
use handshake_shell_part::PartContext;
use handshake_text_pane::actor;
use serde_json::Value;

use crate::contents::{name_of, Comparison, Content};
use crate::part::{ComparePart, Focus};

/// Commands beside those of the text.
pub(crate) const OWN: [&str; 12] = [
    "compare_with_saved",
    "compare_with_clipboard",
    "compare_files",
    "show_timeline",
    "next_change",
    "previous_change",
    "compare_inline",
    "compare_hide_unchanged",
    "compare_blanks",
    "save",
    "copy",
    "paste",
];

impl ComparePart {
    /// One of the commands that only change what is shown here. False: it is another one, or there is nothing to go to.
    pub fn choose(&mut self, command: &str) -> bool {
        match command {
            "next_change" => return self.step_change(false),
            "previous_change" => return self.step_change(true),
            "compare_inline" => {
                self.choices.inline = !self.choices.inline;
                // The old side is not there in one column.
                self.active.1 = true;
            }
            "compare_hide_unchanged" => self.choices.hides_unchanged = !self.choices.hides_unchanged,
            "compare_blanks" => self.choices.blanks = !self.choices.blanks,
            _ => return false,
        }
        true
    }

    pub fn run_command(&mut self, command: &'static Command, args: Option<&Value>, context: &mut PartContext<'_>) -> bool {
        let by = actor(context.origin);
        match command.name {
            "compare_with_saved" => self.compare_front(context, |_, path| {
                let path = path.ok_or("This text was never saved.")?;
                Ok((format!("{}: what is not saved", name_of(&path)), Content::Saved(path)))
            }),
            "compare_with_clipboard" => self.compare_front(context, |context, path| {
                let text = context.paste().map_err(|code| format!("The clipboard was not read ({code})."))?;
                let text = text.ok_or("There is no text on the clipboard.")?;
                let title = "Clipboard and the open file".to_owned();
                Ok((title, Content::Text { name: "Clipboard".to_owned(), path, text }))
            }),
            // The dialog of Windows is only for the person.
            "compare_files" => {
                let has_file = self.files.front().is_some();
                let Some(waker) = self.waker.clone().filter(|_| by == Actor::Person && has_file) else { return false };
                self.problem = self.choosing.start(waker).err();
                true
            }
            "show_timeline" => {
                let Some(path) = self.files.front().and_then(|id| self.files.file(id)?.path) else { return false };
                self.list_older(path);
                context.show(crate::PART);
                true
            }
            "save" => {
                let file = self.sections.get(self.active.0).and_then(|section| section.new.file);
                let Some(file) = file else { return false };
                self.problem = self.files.save(file, by).err();
                true
            }
            name if self.choose(name) => true,
            _ if self.focus == Focus::Bar => false,
            _ if self.focus == Focus::List => self.list.run(command, args, context),
            name => self.active_pane().is_some_and(|pane| pane.run(name, context).is_some()),
        }
    }

    /// Compares the file in front with what `old` gives for it.
    fn compare_front(
        &mut self,
        context: &mut PartContext<'_>,
        old: impl FnOnce(&PartContext<'_>, Option<std::path::PathBuf>) -> Result<(String, Content), String>,
    ) -> bool {
        let Some(front) = self.files.front().and_then(|id| self.files.file(id)) else { return false };
        match old(context, front.path) {
            Ok((title, old)) => self.comparisons.show(Comparison::of(title, old, Content::Open(front.id))),
            Err(why) => self.problem = Some(why),
        }
        context.show(crate::PART);
        true
    }

    /// The file that was chosen in the dialog, beside the one in front.
    pub fn chosen(&mut self) {
        match self.choosing.take() {
            Ok(None) => {}
            Ok(Some(path)) => {
                let Some(front) = self.files.front().and_then(|id| self.files.file(id)) else { return };
                let title = format!("{} \u{2194} {}", front.name, name_of(&path));
                self.comparisons.show(Comparison::of(title, Content::Open(front.id), Content::File(path)));
            }
            Err(why) => self.problem = Some(why),
        }
    }
}
