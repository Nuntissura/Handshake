//! In one column: the lines that were taken away, drawn in the rooms that the view of the new text leaves for them.

use handshake_code_documents::TextDocument;
use handshake_shell_part::PartFrame;
use handshake_text_drawing::{LaidRow, Mark, MarkLook, Row, RowLook};
use handshake_text_pane::{code_color, Options, TextPane};
use kumihimo_ui::display::Prim;
use kumihimo_ui::geom::{Point, Rect, Rgba8};
use kumihimo_ui::paragraph::RunStyle;
use kumihimo_ui::tokens::ColorToken;

use crate::changes::Changes;
use crate::section::WORDS;

pub(crate) fn draw(changes: &Changes, pane: &TextPane, old: &TextDocument, look: &Options, shown: Rect, frame: &mut PartFrame<'_>) {
    let (buffer, _) = old.text();
    let line_height = look.line_height_of(look.size);
    let style = RunStyle { size: look.size, weight: if look.bold { 700 } else { 400 }, mono: true, tnum: false };
    let mut row_look = RowLook { style, line_height, width: None, indent: 0.0, tab_width: 1.0, blanks: look.blanks };
    let letter = LaidRow::lay_out(Row { text: "0".to_owned(), ..Row::default() }, &row_look, None, frame.text).width();
    row_look.tab_width = (letter * old.indent().width.max(1) as f32).max(1.0);
    let (ground, moved_ground) = (frame.design.color(ColorToken::StatusErrorBg), frame.design.color(ColorToken::StatusInfoBg));
    let fill = Rgba8 { a: WORDS, ..frame.design.color(ColorToken::StatusError) };
    for (line, room) in pane.room_rects() {
        let Some(change) = changes.changes.iter().find(|change| change.new.start == line && !change.old.is_empty()) else {
            continue;
        };
        let clip = Rect::new(room.x0, room.y0.max(shown.y0), room.x1.min(shown.x1), room.y1.min(shown.y1));
        frame.list.push(Prim::PushScissor(clip));
        for (step, number) in change.old.clone().enumerate() {
            let top = room.y0 + step as f32 * line_height;
            let Some(start) = buffer.line_to_byte(number).filter(|_| top + line_height > clip.y0 && top < clip.y1) else {
                continue;
            };
            let end = buffer.line_to_byte(number + 1).unwrap_or(buffer.len_bytes()).max(start);
            let text = buffer.byte_slice_to_string(start..end).trim_end_matches(['\r', '\n']).to_owned();
            let end = start + text.len();
            let own = |from: usize, to: usize| (from.clamp(start, end) - start)..(to.clamp(start, end) - start);
            let spans = old.colours(start..end).0;
            let colors = spans.iter().map(|span| {
                (own(span.byte_range.start, span.byte_range.end), code_color(frame.design, span.scope))
            });
            let marks = change.old_words.iter().map(|range| own(range.start, range.end)).filter(|range| !range.is_empty());
            let row = Row {
                text,
                colors: colors.filter(|(range, _)| !range.is_empty()).collect(),
                marks: marks.map(|range| Mark { range, look: MarkLook::Fill(fill) }).collect(),
                ..Row::default()
            };
            let is_moved = changes.moved.iter().any(|moved| moved.old.contains(&number));
            let color = if is_moved { moved_ground } else { ground };
            frame.list.push(Prim::Rect { rect: Rect::new(room.x0, top, room.x1, top + line_height), color });
            let laid = LaidRow::lay_out(row, &row_look, None, frame.text);
            laid.draw(frame.design, Point::new(room.x0 - pane.scrolled_sideways(), top), &[], frame.list);
        }
        frame.list.push(Prim::PopScissor);
    }
}
