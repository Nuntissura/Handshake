//! One search text for the code file and the note that are open side by side: what the person looks for in
//! one of them is looked for in the other too, and closing the search in one closes both.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Surface {
    Code,
    Note,
    /// The page that searches the whole workspace.
    Files,
}

/// The search texts on screen now; `None` where no search is open.
#[derive(Clone, Copy, Debug)]
pub struct Seen<'a> {
    pub active: Surface,
    pub code: Option<&'a str>,
    pub note: Option<&'a str>,
    pub files: Option<&'a str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Look for this in the code file, without taking the caret there.
    Code(String),
    Note(String),
    CloseBoth,
}

#[derive(Debug, Default)]
pub struct SharedFind {
    is_open: bool,
}

impl SharedFind {
    /// The search of the whole workspace opened beside an editor.
    pub fn open(&mut self) {
        self.is_open = true;
    }

    /// Call it when something was drawn; it only answers when the two differ.
    pub fn update(&mut self, seen: Seen<'_>) -> Option<Effect> {
        let (leading, following, follow): (_, _, fn(String) -> Effect) = match seen.active {
            Surface::Code => (seen.code, seen.note, Effect::Note),
            Surface::Note => (seen.note, seen.code, Effect::Code),
            // It opens by its own command and not because its page is in front.
            Surface::Files if !self.is_open => return None,
            Surface::Files => (Some(seen.files?), seen.note, Effect::Note),
        };
        let was_open = std::mem::replace(&mut self.is_open, leading.is_some());
        match leading {
            Some(text) if following != Some(text) => Some(follow(text.to_owned())),
            Some(_) => None,
            None => was_open.then_some(Effect::CloseBoth),
        }
    }
}
