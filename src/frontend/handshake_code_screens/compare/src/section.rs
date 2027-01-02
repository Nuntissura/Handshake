//! One pair: what is different in it, and its two views.

use std::ops::Range;
use std::time::Duration;

use handshake_code_documents::OpenFiles;
use handshake_code_editor_view_model::late::Late;
use handshake_shell_part::PartFrame;
use handshake_text_pane::{LineLook, Options, Sign, TextPane};
use handshake_text_view_session::FoldRegion;
use kumihimo_ui::design::Design;
use kumihimo_ui::geom::{Rect, Rgba8};
use kumihimo_ui::tokens::ColorToken;

use crate::changes::{Change, Changes};
use crate::contents::Pair;
use crate::old_lines;
use crate::side::Side;

/// So many pairs are compared at the same time.
const AT_ONCE: usize = 4;
/// Between the two sides.
const BETWEEN: f32 = 1.0;
/// How strongly the changed words stand out.
pub(crate) const WORDS: u8 = 70;

/// What the person chose for the whole view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Choices {
    /// In one column: what was taken away stands above what came.
    pub inline: bool,
    pub hides_unchanged: bool,
    /// Blanks at the start and end of a line count.
    pub blanks: bool,
}

impl Default for Choices {
    fn default() -> Self {
        Self { inline: false, hides_unchanged: false, blanks: true }
    }
}

/// The old and the new text that were compared, each as its document and revision, and whether blanks counted.
type Compared = ((u64, u64), (u64, u64), bool);

pub(crate) struct Section {
    pub name: String,
    pub old: Side,
    pub new: Side,
    pub changes: Changes,
    compared: Option<Compared>,
    late: Late<Compared, Changes>,
    is_comparing: bool,
    /// What the views were given last: the choices, and a colour of the design.
    decorated: Option<(Choices, Rgba8)>,
    /// Lines that can be hidden, in the old and the new text, and whether they are.
    regions: Vec<(Range<usize>, Range<usize>, bool)>,
    /// Only its head is shown.
    pub closed: bool,
}

impl Section {
    pub fn new(number: usize, pair: Pair, opens: bool, files: &OpenFiles) -> Self {
        Self {
            name: pair.name,
            old: Side::new(format!("compare.old-{number}"), pair.old, false, false, files),
            new: Side::new(format!("compare.new-{number}"), pair.new, true, opens, files),
            changes: Changes::default(),
            compared: None,
            late: Late::default(),
            is_comparing: false,
            decorated: None,
            regions: Vec::new(),
            closed: false,
        }
    }

    pub fn side(&mut self, new: bool) -> &mut Side {
        if new { &mut self.new } else { &mut self.old }
    }

    /// Why it cannot be compared.
    pub fn error(&self) -> Option<&str> {
        let failed = |side: &'_ Side| side.document.is_none() && side.error.is_some();
        [&self.old, &self.new].into_iter().find(|side| failed(side))?.error.as_deref()
    }

    pub fn is_compared(&self) -> bool {
        self.compared.is_some()
    }

    /// Compares the texts of now. True: that is still going on. `running` counts the pairs that do.
    pub fn compare(&mut self, blanks: bool, running: &mut usize) -> bool {
        let (Some(old), Some(new)) = (&self.old.document, &self.new.document) else { return false };
        let ((old, old_revision), (new, new_revision)) = (old.text(), new.text());
        let key = ((self.old.documents, old_revision), (self.new.documents, new_revision), blanks);
        if self.compared == Some(key) {
            return false;
        }
        if !self.is_comparing && *running >= AT_ONCE {
            return true;
        }
        let job = move || Changes::between(&old.to_string(), &new.to_string(), blanks);
        let Some(made) = self.late.take_or_start(key, job) else {
            self.is_comparing = true;
            *running += 1;
            return true;
        };
        self.is_comparing = false;
        self.compared = Some(key);
        self.decorated = None;
        // Comparing only fails when a text is beyond all measure: then it is shown without changes.
        self.changes = made.unwrap_or_default();
        false
    }

    /// Gives the views their colours, rooms and hidden lines.
    pub fn decorate(&mut self, choices: Choices, design: &Design) {
        let now = (choices, design.color(ColorToken::StatusErrorBg));
        if self.decorated == Some(now) || self.compared.is_none() {
            return;
        }
        self.decorated = Some(now);
        let opened: Vec<_> = self.regions.iter().filter(|(.., hidden)| !hidden).map(|(_, new, _)| new.clone()).collect();
        let is_opened = |new: &Range<usize>| opened.iter().any(|one| one.start < new.end && new.start < one.end);
        let unchanged = if choices.hides_unchanged { self.changes.unchanged() } else { Vec::new() };
        self.regions = unchanged
            .into_iter()
            .map(|(old, new)| {
                let hidden = !is_opened(&new);
                (old, new, hidden)
            })
            .collect();
        for is_new in [false, true] {
            let (looks, below) = lines_of(&self.changes, choices.inline, is_new, design);
            let fold = |(old, new, hidden): &(Range<usize>, Range<usize>, bool)| {
                let lines = if is_new { new } else { old };
                FoldRegion { start_line: lines.start, end_line: lines.end - 1, folded: *hidden, label: String::new() }
            };
            let folds = self.regions.iter().map(fold).collect();
            let words = self.changes.changes.iter().flat_map(|change| if is_new { &change.new_words } else { &change.old_words });
            let color = design.color(if is_new { ColorToken::StatusSuccess } else { ColorToken::StatusError });
            let fills = words.map(|range| (range.clone(), Rgba8 { a: WORDS, ..color })).collect();
            if let Some(pane) = &mut self.side(is_new).pane {
                pane.set_lines(looks);
                pane.set_room_below(below);
                pane.set_fills(fills);
                // Those of before go first: what was hidden at a line then does not count for what begins there now.
                pane.view().set_folds(Vec::new());
                pane.view().set_folds(folds);
            }
        }
    }

    /// The rows that both sides have, with the rooms and without what is hidden.
    pub fn rows(&self, inline: bool) -> usize {
        if self.compared.is_none() {
            let lines = |side: &Side| side.document.as_ref().map_or(1, |document| document.text().0.len_lines());
            return if inline { lines(&self.new) } else { lines(&self.old).max(lines(&self.new)) };
        }
        self.changes.new_lines + rooms(&self.changes.changes, inline) - self.hidden_before(usize::MAX)
    }

    /// The rows above this change.
    pub fn rows_before(&self, change: &Change, inline: bool) -> usize {
        let changes = &self.changes.changes;
        let before = changes.partition_point(|one| (one.new.start, one.old.start) < (change.new.start, change.old.start));
        change.new.start + rooms(&changes[..before], inline) - self.hidden_before(change.new.start)
    }

    fn hidden_before(&self, line: usize) -> usize {
        let hidden = self.regions.iter().filter(|(_, new, hidden)| *hidden && new.end <= line);
        hidden.map(|(_, new, _)| new.len() - 1).sum()
    }

    /// Lines that the person showed or hid on one side become so on the other. Whether there were any.
    pub fn match_hidden(&mut self) -> bool {
        let mut changed = false;
        for (old, new, hidden) in &mut self.regions {
            let mut sides = [(&mut self.new.pane, new.start), (&mut self.old.pane, old.start)];
            let differs = |(pane, line): &mut (&mut Option<TextPane>, usize), hidden: bool| {
                let Some(pane) = pane else { return false };
                pane.view().folds().region_starting_at(*line).is_some_and(|region| region.folded != hidden)
            };
            if !sides.iter_mut().any(|side| differs(side, *hidden)) {
                continue;
            }
            (*hidden, changed) = (!*hidden, true);
            for side in &mut sides {
                if differs(side, *hidden) {
                    if let Some(pane) = side.0 {
                        pane.view().toggle_fold(side.1);
                    }
                }
            }
        }
        changed
    }

    /// Draws what of `area` is in `view`. `active` is the side with the keyboard. Gives how far a view wants to scroll by
    /// itself, because its caret moved or because text is being selected beyond its edge.
    pub fn draw(&mut self, area: Rect, view: Rect, inline: bool, active: Option<bool>, look: &Options, frame: &mut PartFrame<'_>) -> f32 {
        let shown = Rect::new(area.x0, area.y0.max(view.y0), area.x1, area.y1.min(view.y1));
        (self.old.place, self.new.place) = (None, None);
        if shown.y1 <= shown.y0 {
            return 0.0;
        }
        let want = shown.y0 - area.y0;
        let middle = ((area.x0 + area.x1) / 2.0).round();
        let places = match inline {
            true => vec![(true, shown)],
            false => vec![(false, Rect { x1: middle, ..shown }), (true, Rect { x0: middle + BETWEEN, ..shown })],
        };
        let (focused, mut again, mut moved) = (frame.focused, frame.again, 0.0);
        for (is_new, place) in places {
            let side = self.side(is_new);
            let Some(pane) = &mut side.pane else { continue };
            side.place = Some(place);
            (frame.focused, frame.again) = (focused && active == Some(is_new), None);
            let now = pane.view().scrolled().0;
            pane.view().scroll(want - now);
            let before = pane.view().scrolled().0;
            pane.draw(place, frame);
            let after = pane.view().scrolled().0;
            if (after - before).abs() > 0.5 {
                moved = after - want;
            } else if (after - want).abs() > 0.5 {
                // It was held back by the height that it had before.
                pane.view().scroll(want - after);
                if (pane.view().scrolled().0 - after).abs() > 0.5 {
                    frame.again = Some(Duration::ZERO);
                }
            }
            again = [again, frame.again].into_iter().flatten().min();
        }
        (frame.focused, frame.again) = (focused, again);
        if let (true, Some(pane), Some(old)) = (inline, &self.new.pane, &self.old.document) {
            old_lines::draw(&self.changes, pane, old, look, shown, frame);
        }
        moved
    }

    /// The change after the caret of the new side, or before it; `from_edge`: the first one, or the last.
    pub fn change_from(&mut self, back: bool, from_edge: bool) -> Option<Change> {
        let changes = &self.changes.changes;
        if from_edge {
            return if back { changes.last() } else { changes.first() }.cloned();
        }
        let view = self.new.pane.as_mut()?.view();
        let line = view.document().text().0.byte_to_line(view.caret())?;
        match back {
            true => changes.iter().rev().find(|change| change.new.start < line).cloned(),
            false => changes.iter().find(|change| change.new.start > line).cloned(),
        }
    }
}

/// The rows that the new side leaves empty beside these changes, or that hold old lines in one column.
fn rooms(changes: &[Change], inline: bool) -> usize {
    let room = |change: &Change| if inline { change.old.len() } else { change.old.len().saturating_sub(change.new.len()) };
    changes.iter().map(room).sum()
}

/// How the lines of one side look, and the room under the last one.
fn lines_of(changes: &Changes, inline: bool, new: bool, design: &Design) -> (Vec<LineLook>, f32) {
    let own_colors = match new {
        true => (ColorToken::StatusSuccessBg, ColorToken::StatusSuccess),
        false => (ColorToken::StatusErrorBg, ColorToken::StatusError),
    };
    let count = if new { changes.new_lines } else { changes.old_lines };
    let (mut looks, mut below): (Vec<LineLook>, f32) = (Vec::new(), 0.0);
    for change in &changes.changes {
        let (own, other) = if new { (&change.new, &change.old) } else { (&change.old, &change.new) };
        for line in own.clone() {
            let is_moved = changes.moved.iter().any(|moved| if new { &moved.new } else { &moved.old }.contains(&line));
            let (ground, sign) = if is_moved { (ColorToken::StatusInfoBg, ColorToken::StatusInfo) } else { own_colors };
            let (ground, sign) = (Some(design.color(ground)), Some(Sign::Bar(design.color(sign))));
            looks.push(LineLook { line, room_above: 0.0, ground, sign });
        }
        let (at, room) = match (inline, new) {
            (true, true) => (own.start, other.len()),
            (true, false) => continue,
            (false, _) => (own.end, other.len().saturating_sub(own.len())),
        };
        if room == 0 {
            continue;
        }
        if at >= count {
            below = room as f32;
        } else if let Some(look) = looks.iter_mut().rev().find(|look| look.line == at) {
            look.room_above = room as f32;
        } else {
            looks.push(LineLook { line: at, room_above: room as f32, ground: None, sign: None });
        }
    }
    (looks, below)
}
