use std::cell::RefCell;
use std::ops::Range;

use document_state::Actor;

use crate::assist::{Assist, Extra, Extras, List, ListEntry, Peek, Tip};
use crate::document::{Change, TextDocument};
use crate::view::TextView;

/// Several helpers of one view as one. What only one can do goes to the first that does it.
#[derive(Default)]
pub struct Several {
    all: Vec<Box<dyn Assist>>,
    /// How many of each kind every helper gave to the last extras.
    extras: RefCell<Vec<Count>>,
    /// How many entries every helper gave to the last menu.
    menu: Vec<usize>,
}

#[derive(Clone, Copy, Default)]
struct Count {
    behind: usize,
    above: usize,
    between: usize,
    signs: usize,
}

impl Several {
    /// In the order of importance.
    pub fn new(all: Vec<Box<dyn Assist>>) -> Self {
        Self { all, ..Self::default() }
    }
}

/// Whose the entry `at` of a joined list is, and its place in the part of that one.
fn owner(counts: impl Iterator<Item = usize>, mut at: usize) -> Option<(usize, usize)> {
    for (of, count) in counts.enumerate() {
        if at < count {
            return Some((of, at));
        }
        at -= count;
    }
    None
}

impl Assist for Several {
    fn opened(&mut self, document: &TextDocument) {
        self.all.iter_mut().for_each(|one| one.opened(document));
    }

    fn frame(&mut self, view: &mut TextView) {
        self.all.iter_mut().for_each(|one| one.frame(view));
    }

    fn clipboard(&mut self, read: &dyn Fn() -> Option<String>) {
        self.all.iter_mut().for_each(|one| one.clipboard(read));
    }

    fn context(&self) -> Vec<&'static str> {
        let mut names: Vec<_> = self.all.iter().flat_map(|one| one.context()).collect();
        names.sort_unstable();
        names.dedup();
        names
    }

    fn run(&mut self, command: &str, view: &mut TextView, actor: Actor) -> bool {
        self.all.iter_mut().any(|one| one.run(command, view, actor))
    }

    fn press(&mut self, at: usize, clicks: u32, view: &mut TextView, actor: Actor) -> bool {
        self.all.iter_mut().any(|one| one.press(at, clicks, view, actor))
    }

    fn follow(&mut self, at: usize, aside: bool, view: &mut TextView, actor: Actor) -> bool {
        self.all.iter_mut().any(|one| one.follow(at, aside, view, actor))
    }

    fn changed(&mut self, change: &Change, view: &mut TextView) {
        self.all.iter_mut().for_each(|one| one.changed(change, view));
    }

    fn typed(&mut self, text: &str, view: &mut TextView, actor: Actor) {
        self.all.iter_mut().for_each(|one| one.typed(text, view, actor));
    }

    fn moved(&mut self, view: &mut TextView, focused: bool) {
        self.all.iter_mut().for_each(|one| one.moved(view, focused));
    }

    fn list(&self) -> Option<List> {
        self.all.iter().find_map(|one| one.list())
    }

    fn pick(&mut self, entry: usize, view: &mut TextView, actor: Actor) {
        if let Some(one) = self.all.iter_mut().find(|one| one.list().is_some()) {
            one.pick(entry, view, actor);
        }
    }

    fn hovered(&mut self, at: Option<usize>, view: &mut TextView) {
        self.all.iter_mut().for_each(|one| one.hovered(at, view));
    }

    fn tip(&self) -> Option<Tip> {
        self.all.iter().find_map(|one| one.tip())
    }

    fn lines_below_words(&self) -> Vec<usize> {
        let mut lines: Vec<_> = self.all.iter().flat_map(|one| one.lines_below_words()).collect();
        lines.sort_unstable();
        lines.dedup();
        lines
    }

    fn extras(&self, lines: Range<usize>) -> Extras {
        let mut all = Extras::default();
        let mut counts = Vec::new();
        for one in &self.all {
            let mut own = one.extras(lines.clone());
            counts.push(Count {
                behind: own.behind.len(),
                above: own.above.len(),
                between: own.between.len(),
                signs: own.signs.len(),
            });
            all.behind.append(&mut own.behind);
            all.above.append(&mut own.above);
            all.between.append(&mut own.between);
            all.signs.append(&mut own.signs);
            // Colours may not overlap, so those of one helper count.
            if all.colours.is_empty() {
                all.colours = own.colours;
            }
        }
        self.extras.replace(counts);
        all
    }

    fn press_extra(&mut self, which: Extra, view: &mut TextView, actor: Actor) {
        let found = {
            let counts = self.extras.borrow();
            let of = |count: fn(&Count) -> usize, at| owner(counts.iter().map(count), at);
            match which {
                Extra::Behind(at) => of(|count| count.behind, at).map(|(one, at)| (one, Extra::Behind(at))),
                Extra::Above(at, word) => of(|count| count.above, at).map(|(one, at)| (one, Extra::Above(at, word))),
                Extra::Between(at) => of(|count| count.between, at).map(|(one, at)| (one, Extra::Between(at))),
                Extra::Sign(at) => of(|count| count.signs, at).map(|(one, at)| (one, Extra::Sign(at))),
            }
        };
        if let Some((one, which)) = found {
            self.all[one].press_extra(which, view, actor);
        }
    }

    fn peek(&self) -> Option<Peek> {
        self.all.iter().find_map(|one| one.peek())
    }

    fn close_peek(&mut self, view: &mut TextView) {
        if let Some(one) = self.all.iter_mut().find(|one| one.peek().is_some()) {
            one.close_peek(view);
        }
    }

    fn menu(&mut self, at: usize, view: &mut TextView) -> Vec<ListEntry> {
        let each: Vec<_> = self.all.iter_mut().map(|one| one.menu(at, view)).collect();
        self.menu = each.iter().map(Vec::len).collect();
        each.into_iter().flatten().collect()
    }

    fn menu_pick(&mut self, entry: usize, view: &mut TextView, actor: Actor) {
        if let Some((one, entry)) = owner(self.menu.iter().copied(), entry) {
            self.all[one].menu_pick(entry, view, actor);
        }
    }
}
