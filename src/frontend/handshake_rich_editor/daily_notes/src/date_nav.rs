//! The day shown in the daily notes and its calendar month.

use chrono::{DateTime, Datelike, Days, NaiveDate, Utc};

/// The fixed number of calendar grid rows (MC-004: 6 rows regardless of month, so no popup reflow).
pub const CALENDAR_ROWS: usize = 6;
/// The number of calendar grid columns (7 days a week).
pub const CALENDAR_COLS: usize = 7;
/// The total fixed calendar cell count (6 × 7 = 42).
pub const CALENDAR_CELLS: usize = CALENDAR_ROWS * CALENDAR_COLS;

/// The `YYYY-MM-DD` storage format the backend journal endpoint expects.
pub const DATE_STORAGE_FMT: &str = "%Y-%m-%d";

/// The PURE date-navigation state: the currently displayed date, "today" (injectable so a test pins a
/// fixed today), and whether the calendar popup is open. No egui — fully unit-testable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DateNav {
    /// The date currently displayed (and opened in the journal).
    pub current: NaiveDate,
    /// "Today" — injected (a fixed mock today in tests; `Local::now().date_naive()` in production).
    pub today: NaiveDate,
    /// Whether the calendar picker popup is open.
    pub calendar_open: bool,
}

impl DateNav {
    /// Build a nav at `current` with the given `today`.
    pub fn new(current: NaiveDate, today: NaiveDate) -> Self {
        Self {
            current,
            today,
            calendar_open: false,
        }
    }

    /// Production constructor: current = today = `chrono::Local::now().date_naive()` (the contract
    /// note — `Local::today()` is deprecated).
    pub fn today_now() -> Self {
        let today = chrono::Local::now().date_naive();
        Self::new(today, today)
    }

    /// Production constructor using the persisted Calendar view timezone,
    /// rather than the operating-system process timezone.
    pub fn today_now_in_timezone(view_tzid: &str) -> Result<Self, String> {
        let today = today_in_timezone_at(Utc::now(), view_tzid)?;
        Ok(Self::new(today, today))
    }

    /// Refresh the Today target after the selected view timezone changes.
    /// The current selection is intentionally retained until Today is invoked.
    pub fn set_today_for_timezone_at(
        &mut self,
        now_utc: DateTime<Utc>,
        view_tzid: &str,
    ) -> Result<NaiveDate, String> {
        self.today = today_in_timezone_at(now_utc, view_tzid)?;
        Ok(self.today)
    }

    /// The current date as the backend `YYYY-MM-DD` string.
    pub fn current_storage(&self) -> String {
        self.current.format(DATE_STORAGE_FMT).to_string()
    }

    /// The current date as a human-readable header (e.g. "Thursday, June 19, 2026").
    pub fn current_display(&self) -> String {
        self.current.format("%A, %B %-d, %Y").to_string()
    }

    /// Move to the previous day (MC-005: chrono `checked_sub_days`, NOT manual math — wraps month/year/
    /// leap correctly). Returns the new current date.
    pub fn prev_day(&mut self) -> NaiveDate {
        if let Some(d) = self.current.checked_sub_days(Days::new(1)) {
            self.current = d;
        }
        self.current
    }

    /// Move to the next day (MC-005: chrono `checked_add_days`). Returns the new current date.
    pub fn next_day(&mut self) -> NaiveDate {
        if let Some(d) = self.current.checked_add_days(Days::new(1)) {
            self.current = d;
        }
        self.current
    }

    /// Jump to today. Returns the new current date.
    pub fn jump_today(&mut self) -> NaiveDate {
        self.current = self.today;
        self.current
    }

    /// Navigate directly to a chosen date (a calendar-cell click). Closes the popup.
    pub fn navigate_to(&mut self, date: NaiveDate) {
        self.current = date;
        self.calendar_open = false;
    }

    /// True when `date` is the currently displayed date (the calendar highlights it).
    pub fn is_current(&self, date: NaiveDate) -> bool {
        date == self.current
    }

    /// True when `date` is today (the calendar highlights it distinctly from the current date).
    pub fn is_today(&self, date: NaiveDate) -> bool {
        date == self.today
    }

    /// The 6×7 = 42 calendar cells for the MONTH containing `current` (MC-004: a FIXED 6-row grid so
    /// the popup never reflows). Leading cells before the 1st and trailing cells after the last day are
    /// `None`; in-month cells carry their `NaiveDate`. The first column is Sunday (the React/Obsidian
    /// convention). The grid always returns exactly [`CALENDAR_CELLS`] entries.
    pub fn month_grid(&self) -> Vec<Option<NaiveDate>> {
        month_grid(self.current.year(), self.current.month())
    }
}

/// Deterministic Today derivation used by both mounted navigation surfaces and
/// controlled-clock tests.
pub fn today_in_timezone_at(now_utc: DateTime<Utc>, view_tzid: &str) -> Result<NaiveDate, String> {
    let tz: chrono_tz::Tz = view_tzid
        .parse()
        .map_err(|_| format!("invalid IANA timezone: {view_tzid}"))?;
    Ok(now_utc.with_timezone(&tz).date_naive())
}

/// Compute the FIXED 6×7 calendar grid (42 cells) for `(year, month)`. The first cell is the Sunday on
/// or before the 1st of the month; in-month days carry their date, out-of-month leading/trailing cells
/// are `None`. Returns exactly [`CALENDAR_CELLS`] entries (MC-004: no month-dependent reflow).
///
/// Uses `NaiveDate::from_ymd_opt(year, month, 1).weekday()` for the first-day column offset (the
/// contract impl-note), with Sunday as column 0.
pub fn month_grid(year: i32, month: u32) -> Vec<Option<NaiveDate>> {
    let mut cells = Vec::with_capacity(CALENDAR_CELLS);
    let Some(first) = NaiveDate::from_ymd_opt(year, month, 1) else {
        // An invalid (year, month) yields an all-empty fixed grid rather than a panic.
        return vec![None; CALENDAR_CELLS];
    };
    // Sunday = column 0. chrono's `num_days_from_sunday()` gives 0 for Sunday … 6 for Saturday.
    let lead = first.weekday().num_days_from_sunday() as usize;
    // The number of days in this month: the day-before the 1st of the next month.
    let days_in_month = days_in_month(year, month);

    for cell in 0..CALENDAR_CELLS {
        if cell < lead {
            cells.push(None); // leading out-of-month cell.
        } else {
            let day_index = cell - lead; // 0-based day within the month.
            if day_index < days_in_month as usize {
                cells.push(NaiveDate::from_ymd_opt(year, month, day_index as u32 + 1));
            } else {
                cells.push(None); // trailing out-of-month cell.
            }
        }
    }
    debug_assert_eq!(cells.len(), CALENDAR_CELLS);
    cells
}

/// The number of days in `(year, month)`, computed from the first of the NEXT month minus one day
/// (chrono-correct for leap years, NOT a hardcoded `[31, 28, …]` table).
pub fn days_in_month(year: i32, month: u32) -> u32 {
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let first_next =
        NaiveDate::from_ymd_opt(next_year, next_month, 1).expect("valid first-of-month");
    first_next
        .checked_sub_days(Days::new(1))
        .map(|d| d.day())
        .unwrap_or(28)
}

/// The outcome of one [`DateNavWidget`] frame: which navigation the operator triggered (if any), so
/// the panel re-opens the journal for the new date. `None` means no navigation this frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DateNavOutcome {
    /// No navigation this frame.
    None,
    /// The displayed date changed to this date — re-open the journal.
    Navigated(NaiveDate),
}
