//! Completion of an attributed CKC module selection.

#[derive(Debug, Clone, Default)]
pub enum SelectEffect {
    #[default]
    Ready,
    AwaitSelection,
    Applied { detail: String },
}

#[derive(Debug, Clone, Default)]
pub struct Select {
    generation: u64,
    semantic: Option<String>,
    effect: SelectEffect,
}

impl Select {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn semantic(&self) -> Option<&str> {
        self.semantic.as_deref()
    }

    pub fn effect(&self) -> &SelectEffect {
        &self.effect
    }

    pub fn is_pending(&self) -> bool {
        matches!(self.effect, SelectEffect::AwaitSelection)
    }

    pub fn begin(&mut self, semantic: String) {
        if self.is_pending() {
            return;
        }
        self.generation = self.generation.wrapping_add(1).max(1);
        self.semantic = Some(semantic);
        self.effect = SelectEffect::AwaitSelection;
    }

    pub fn update(&mut self, ckc_selected: bool, render: impl FnOnce() -> String) -> &SelectEffect {
        if self.is_pending() && ckc_selected {
            self.effect = SelectEffect::Applied { detail: render() };
        }
        &self.effect
    }
}
