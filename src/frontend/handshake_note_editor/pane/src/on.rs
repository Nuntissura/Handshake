//! What holds at the cursor, for the buttons above a note, and the tag that one of them begins.

use handshake_note_structure::{Colour, Frame, Kind, Signs, What};
use handshake_shell_part::PartContext;
use handshake_text_pane::actor;

use crate::pane::NotePane;
use crate::View;

impl NotePane {
    /// The commands whose result is there already at the cursor.
    pub fn tools_on(&self) -> Vec<&'static str> {
        let note = &self.shown.note;
        let at = self.caret().min(note.text().len());
        let mut on = Vec::new();
        for (_, piece) in note.pieces_at(at) {
            match &piece.what {
                What::Strong => on.push("toggle_bold"),
                What::Emphasis => on.push("toggle_italic"),
                What::Strike => on.push("toggle_strike"),
                What::Underline => on.push("toggle_underline"),
                What::Code => on.push("toggle_code"),
                What::Link { .. } | What::Wiki { .. } => on.push("insert_link"),
                What::Highlight(colour) => {
                    on.push("toggle_highlight");
                    on.extend(colour.map(|colour| match colour {
                        Colour::Red => "highlight_red",
                        Colour::Orange => "highlight_orange",
                        Colour::Yellow => "highlight_yellow",
                        Colour::Green => "highlight_green",
                        Colour::Blue => "highlight_blue",
                        Colour::Purple => "highlight_purple",
                    }));
                }
                _ => {}
            }
        }
        let Some((_, _, line)) = note.line_at(at) else { return on };
        match line.kind {
            Kind::Heading { level } => {
                on.push(match level {
                    0 | 1 => "set_heading_1",
                    2 => "set_heading_2",
                    3 => "set_heading_3",
                    4 => "set_heading_4",
                    5 => "set_heading_5",
                    _ => "set_heading_6",
                });
            }
            Kind::Code(_) | Kind::Fence(_) => on.push("set_code_block"),
            _ => {}
        }
        if line.task().is_some() {
            on.push("toggle_task_list");
        } else if let Some(sign) = line.signs.iter().rev().find(|sign| matches!(sign.what, Signs::Bullet | Signs::Number)) {
            on.push(if sign.what == Signs::Bullet { "toggle_bullet_list" } else { "toggle_ordered_list" });
        }
        if line.frames.iter().any(|frame| matches!(frame, Frame::Quote)) {
            on.push("set_blockquote");
        }
        on
    }

    /// Begins a tag at every cursor, as if `#` was typed there.
    pub fn begin_tag(&mut self, context: &PartContext<'_>) {
        if self.view() == View::Reading {
            return;
        }
        let text = self.shown.note.text();
        let apart = text[..self.caret().min(text.len())].chars().next_back().is_none_or(char::is_whitespace);
        let by = actor(context.origin);
        self.typed("#", context, |view| view.insert(if apart { "#" } else { " #" }, by));
    }
}
