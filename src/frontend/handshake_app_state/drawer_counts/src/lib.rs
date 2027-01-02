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

/// The day of `now` in UTC, as `YYYY-MM-DD`: the key of a daily note. Days to a date after Howard Hinnant's
/// `civil_from_days` (public domain).
pub fn utc_date(now: std::time::SystemTime) -> String {
    let since = now.duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_secs());
    let days = (since / 86_400) as i64 + 719_468;
    let era = days / 146_097;
    let day_of_era = days % 146_097;
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    // The years begin with March here.
    let from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * from_march + 2) / 5 + 1;
    let month = if from_march < 10 { from_march + 3 } else { from_march - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}
