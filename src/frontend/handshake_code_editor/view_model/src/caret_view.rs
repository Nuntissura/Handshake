//! Keeps the caret on screen, in plain numbers.

/// Which caret the view showed last.
#[derive(Debug, Default)]
pub struct CaretView {
    followed: Option<usize>,
    /// An edit asked for the caret to be shown, even where it did not move (Delete).
    asked: bool,
}

impl CaretView {
    pub fn ask(&mut self) {
        self.asked = true;
    }

    /// Takes `head` as shown without scrolling to it (Select All).
    pub fn accept(&mut self, head: usize) {
        self.followed = Some(head);
        self.asked = false;
    }

    /// Whether the next frame has to scroll, so that the host can ask for one.
    pub fn is_behind(&self, head: usize) -> bool {
        self.asked || self.followed.is_some_and(|followed| followed != head)
    }

    /// Whether the view has to show `head` now. The first look at a document does not scroll.
    pub fn take(&mut self, head: usize) -> bool {
        let behind = self.is_behind(head);
        self.accept(head);
        behind
    }
}

/// The scroll position that brings `from..to` into a view of `size`, or `None` when it is already there.
pub fn scroll_to_show(offset: f32, size: f32, from: f32, to: f32, margin: f32) -> Option<f32> {
    if size <= 0.0 {
        return None;
    }
    let margin = margin.min(((size - (to - from)) / 2.0).max(0.0));
    if from - margin < offset - 0.5 {
        let target = (from - margin).max(0.0);
        (target < offset - 0.5).then_some(target)
    } else if to + margin > offset + size + 0.5 {
        Some((to + margin - size).max(0.0))
    } else {
        None
    }
}
