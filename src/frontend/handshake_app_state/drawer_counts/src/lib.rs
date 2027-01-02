//! What the cards of the bottom drawer show. They are read once each time the drawer opens, and again
//! when another workspace opens while the drawer is open.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Card {
    /// The journal page of today.
    Agenda,
    /// Saved views.
    Lists,
    Notes,
}

impl Card {
    pub const ALL: [Self; 3] = [Self::Agenda, Self::Lists, Self::Notes];
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Count {
    pub number: usize,
    pub line: String,
}

/// After a failed read the last numbers stay, next to the error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    pub count: Count,
    pub loading: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub turn: u64,
    pub workspace: String,
    pub card: Card,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub turn: u64,
    pub card: Card,
    pub result: Result<Count, String>,
}

#[derive(Debug, Clone, Copy)]
pub struct Inputs<'a> {
    pub open: bool,
    /// Empty when no workspace is open.
    pub workspace: &'a str,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Update {
    pub asks: Vec<Ask>,
    pub changed: bool,
}

#[derive(Debug)]
pub struct DrawerCounts {
    cards: [Shown; 3],
    /// The workspace that the open drawer shows. None while the drawer is closed.
    shows: Option<String>,
    turn: u64,
}

impl Default for DrawerCounts {
    fn default() -> Self {
        Self { cards: std::array::from_fn(|_| empty("—")), shows: None, turn: 0 }
    }
}

impl DrawerCounts {
    pub fn card(&self, card: Card) -> &Shown {
        &self.cards[card as usize]
    }

    /// Call it in every frame: it does nothing until the drawer, the workspace or an answer changes.
    pub fn update(&mut self, answers: Vec<Answer>, inputs: Inputs<'_>) -> Update {
        let mut update = Update::default();
        for answer in answers.into_iter().filter(|answer| answer.turn == self.turn) {
            let card = &mut self.cards[answer.card as usize];
            card.loading = false;
            match answer.result {
                Ok(count) => {
                    card.count = count;
                    card.error = None;
                }
                Err(error) => card.error = Some(error),
            }
            update.changed = true;
        }
        let shows = inputs.open.then_some(inputs.workspace);
        if self.shows.as_deref() == shows {
            return update;
        }
        self.shows = shows.map(str::to_owned);
        let Some(workspace) = shows else { return update };
        self.turn += 1;
        update.changed = true;
        if workspace.is_empty() {
            self.cards = std::array::from_fn(|_| empty("No workspace"));
            return update;
        }
        for card in &mut self.cards {
            card.loading = true;
            card.error = None;
        }
        update.asks = Card::ALL
            .map(|card| Ask { turn: self.turn, workspace: workspace.to_owned(), card })
            .into();
        update
    }
}

fn empty(line: &str) -> Shown {
    Shown { count: Count { number: 0, line: line.to_owned() }, loading: false, error: None }
}
