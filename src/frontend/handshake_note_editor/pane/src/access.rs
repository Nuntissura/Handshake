//! The note for screen readers and models: its text as shown, and everything that can be clicked in it.

use handshake_note_presentation::View;
use handshake_shell_part::accessibility::accesskit::{Action, Node, Rect as Bounds, Role, Toggled};
use handshake_shell_part::accessibility::{RequestData, SemanticNode};
use handshake_shell_part::{node_key, PartAction, PartContext, PartTree};
use handshake_text_pane::actor;
use kumihimo_ui::geom::{Point, Rect};

use crate::pane::NotePane;

/// A task or a callout that folds, in view.
struct Clickable {
    at: usize,
    id: String,
    is_task: bool,
    /// Ticked, or open.
    on: bool,
    rect: Rect,
    words: String,
}

fn bounds(rect: Rect) -> Bounds {
    Bounds::new(rect.x0.into(), rect.y0.into(), rect.x1.into(), rect.y1.into())
}

impl NotePane {
    fn list_id(&self) -> String {
        format!("{}.list", self.id)
    }

    fn offers_id(&self) -> String {
        format!("{}.offers", self.id)
    }

    fn clickables(&self) -> Vec<Clickable> {
        let mut found = Vec::new();
        for (_, top, line) in self.rows.in_view() {
            let place = |rect: Rect| rect.translate(self.column.x0, self.column.y0 + top);
            let words = line.laid.text().trim().to_owned();
            if let (Some(rect), Some(check)) = (line.check(), &line.row.check) {
                let at = check.range.start;
                let (id, on) = (format!("{}.task-{at}", self.id), check.status != ' ');
                found.push(Clickable { at, id, is_task: true, on, rect: place(rect), words: words.clone() });
            }
            if let (Some(rect), Some(on)) = (line.arrow(), line.row.open) {
                let at = line.row.range.start;
                let id = format!("{}.fold-{at}", self.id);
                found.push(Clickable { at, id, is_task: false, on, rect: place(rect), words });
            }
        }
        found
    }

    pub fn accessibility(&self, tree: &mut PartTree) {
        let mut node = Node::new(Role::MultilineTextInput);
        node.set_author_id(self.id.clone());
        node.set_label(self.name());
        node.set_description(match self.shown.view {
            View::Layout => "Live preview",
            View::Source => "Source",
            View::Reading => "Reading view",
        });
        node.set_bounds(bounds(self.area));
        node.add_action(Action::Focus);
        node.add_action(Action::ScrollUp);
        node.add_action(Action::ScrollDown);
        if self.shown.view == View::Reading {
            node.set_read_only();
        } else {
            node.add_action(Action::SetValue);
            node.add_action(Action::ReplaceSelectedText);
        }
        let key = node_key(&self.id);
        tree.add(None, SemanticNode::new(key, node));
        if self.focused {
            tree.focus = Some(key);
        }
        self.text_node(tree);
        for one in self.clickables() {
            let mut node = Node::new(if one.is_task { Role::CheckBox } else { Role::Button });
            node.set_author_id(one.id.clone());
            node.set_label(one.words);
            if one.is_task {
                node.set_toggled(if one.on { Toggled::True } else { Toggled::False });
            } else {
                node.set_expanded(one.on);
            }
            node.set_bounds(bounds(one.rect));
            node.add_action(Action::Click);
            tree.add(None, SemanticNode::new(node_key(&one.id), node));
        }
        if let Some(embeds) = &self.shown.embeds {
            for (_, top, line) in self.rows.in_view() {
                embeds.accessibility(line, Point::new(self.column.x0, self.column.y0 + top), tree);
            }
            embeds.accessibility_enlarged(tree);
        }
        if let Some(choose) = &self.choose {
            choose.accessibility(&self.list_id(), tree);
        }
        self.list.accessibility(&self.offers_id(), "Suggestions", tree);
    }

    /// The text in view by character and word, with the primary selection when its caret is in view.
    fn text_node(&self, tree: &mut PartTree) {
        let (mut text, mut runs) = (String::new(), Vec::new());
        let primary = self.view.selections().cursors.primary();
        let (mut anchor, mut focus) = (None, None);
        // Lines on the screen, over all lines of the note.
        let mut lines = 0;
        for (_, top, line) in self.rows.in_view() {
            let from = text.len();
            let range = &line.row.range;
            let place = |at: usize| {
                (range.start <= at && at <= range.end).then(|| from + line.laid.to_shown(at - range.start))
            };
            anchor = anchor.or_else(|| place(primary.anchor));
            focus = focus.or_else(|| place(primary.head));
            text.push_str(line.laid.text());
            text.push('\n');
            let (x, y) = (self.column.x0 + line.x - self.area.x0, self.column.y0 + top + line.above - self.area.y0);
            let many = runs.len();
            for mut run in line.laid.runs() {
                run.line += lines;
                run.range = run.range.start + from..run.range.end + from;
                run.bounds = run.bounds.translate(x, y);
                runs.push(run);
            }
            lines += line.laid.lines().max(1);
            // The line break belongs to the last run of its line.
            if let Some(run) = runs[many..].last_mut() {
                run.range.end = text.len();
                run.character_lengths.push(1);
                run.character_positions.push(run.bounds.w());
                run.character_widths.push(0.0);
                match run.word_lengths.last_mut().filter(|length| **length < u8::MAX) {
                    Some(length) => *length += 1,
                    None => run.word_lengths.push(1),
                }
            }
        }
        // A selection that begins out of view is told from the edge of the view.
        let edge = if primary.anchor < primary.head { 0 } else { text.len().saturating_sub(1) };
        let selection = focus.map(|focus| (anchor.unwrap_or(edge), focus));
        tree.text(&self.id, &text, &runs, selection);
    }

    /// What an assistive tool or a model asked. True: it was for this note.
    pub fn action(&mut self, action: &PartAction<'_>, context: &mut PartContext<'_>) -> bool {
        let by = actor(context.origin);
        let entry = self.choose.as_ref().and_then(|choose| choose.entry_of(&self.list_id(), |id| action.is_for(id)));
        if let Some(entry) = entry {
            if action.action == Action::Click {
                self.choose(entry, by);
            }
            return true;
        }
        if let Some(entry) = self.list.entry_of(&self.offers_id(), |id| action.is_for(id)) {
            if action.action == Action::Click {
                self.pick(entry, context);
            }
            return true;
        }
        if let Some(one) = self.clickables().into_iter().find(|one| action.is_for(&one.id)) {
            if action.action == Action::Click {
                if one.is_task { self.tick(one.at, by) } else { self.fold_at(one.at) };
            }
            return true;
        }
        let sources: Vec<_> = self.rows.in_view().flat_map(|(_, _, line)| &line.embeds).map(|one| one.source.clone()).collect();
        let clicked = match (&mut self.shown.embeds, action.action) {
            (Some(embeds), Action::Click) => embeds.click(action.node.0, &sources),
            _ => None,
        };
        if let Some(wish) = clicked {
            if let Some((source, wish)) = wish {
                self.grant(&source, wish, by);
            }
            return true;
        }
        if !action.is_for(&self.id) {
            return false;
        }
        let writes = self.shown.view != View::Reading;
        match (action.action, action.data) {
            // The whole text, in one undo step.
            (Action::SetValue, Some(RequestData::Value(text))) if writes => {
                let all = 0..self.text().len();
                self.view.replace(all, text, by);
            }
            (Action::ReplaceSelectedText, Some(RequestData::Value(text))) if writes => _ = self.view.insert(text, by),
            (Action::ScrollUp, _) => _ = self.run("scroll_page_up", context),
            (Action::ScrollDown, _) => _ = self.run("scroll_page_down", context),
            _ => {}
        }
        true
    }
}
