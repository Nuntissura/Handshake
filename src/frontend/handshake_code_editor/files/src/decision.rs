//! What only the person at this computer decides about their code. A model that acts in the app is refused.

/// A decision that loses or replaces text which exists nowhere else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    DiscardUnsaved,
    OverwriteOutsideChange,
    PickSaveTarget,
}

impl Decision {
    /// Why it is not carried out, or `None` when it is.
    pub fn refused(self, by_model: bool) -> Option<&'static str> {
        by_model.then_some(match self {
            Self::DiscardUnsaved => "Only the person at this computer discards unsaved code.",
            Self::OverwriteOutsideChange => "Only the person at this computer writes over the other change.",
            Self::PickSaveTarget => "Only the person at this computer picks where a file is saved.",
        })
    }
}
