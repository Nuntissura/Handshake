//! Date navigation for the daily-notes / journal surface (WP-KERNEL-012 MT-019).
//!
//! [`DateNav`] is a PURE date-arithmetic + calendar-grid state holder (no egui), so prev/next/today
//! and the month grid are FULLY unit-testable with NO GUI. [`DateNavWidget`] is the thin egui view
//! over it (prev/next/today buttons + the current-date display + a calendar popup) that emits the
//! stable AccessKit author_ids the ACs assert.
//!
//! ## Date arithmetic (KERNEL_BUILDER gate)
//!
//! - `chrono::Local::now().date_naive()` for today (`today()` is deprecated in chrono 0.4.23+).
//! - prev/next via `NaiveDate::checked_add_days(Days::new(1))` (MC-005: 2026-01-31 + 1 = 2026-02-01,
//!   leap years handled by chrono — NOT manual day-of-month math).
//!
//! ## Calendar grid (MC-004)
//!
//! The month grid allocates EXACTLY 6 rows × 7 columns regardless of the month's real week count, so
//! the popup never reflows between months (a month starting on Saturday spans 6 rows; February in a
//! common year fits in 4-5 — both render as a fixed 6×7 grid). [`month_grid`] returns the 42 cells
//! (leading/trailing days are `None`) so a kittest can assert the day numbers + the fixed cell count.

use chrono::{Datelike, NaiveDate};
pub use handshake_rich_editor_daily_notes::date_nav::*;

use egui::accesskit;

use crate::accessibility;
use crate::theme::HsPalette;

/// The stable AccessKit author_ids for the date-nav controls (the AC-11 contract ids). Exposed as
/// consts so the panel, the tests, and the User Manual reference the SAME strings.
pub const PREV_DAY_ID: &str = "journal-prev-day";
pub const NEXT_DAY_ID: &str = "journal-next-day";
pub const TODAY_ID: &str = "journal-today";
pub const CALENDAR_TOGGLE_ID: &str = "journal-calendar-toggle";
pub const DATE_DISPLAY_ID: &str = "journal-date-display";

/// Stable AccessKit identities for one mounted date-navigation surface. A pane may mount more than
/// one [`DateNavWidget`] (for example the Calendar overview plus the embedded MT-019 editor), so the
/// identity set is explicit rather than inferred from DOM order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DateNavAuthorIds {
    pub prev_day: &'static str,
    pub next_day: &'static str,
    pub today: &'static str,
    pub calendar_toggle: &'static str,
    pub date_display: &'static str,
    pub calendar_grid: &'static str,
    pub calendar_day_prefix: &'static str,
}

/// Canonical MT-019 editor date-navigation identities.
pub const JOURNAL_DATE_NAV_AUTHOR_IDS: DateNavAuthorIds = DateNavAuthorIds {
    prev_day: PREV_DAY_ID,
    next_day: NEXT_DAY_ID,
    today: TODAY_ID,
    calendar_toggle: CALENDAR_TOGGLE_ID,
    date_display: DATE_DISPLAY_ID,
    calendar_grid: "journal-calendar-grid",
    calendar_day_prefix: "journal-calendar-day-",
};

/// Calendar-overview identities used by the outer Daily Journal panel. These remain distinct from
/// [`JOURNAL_DATE_NAV_AUTHOR_IDS`] when both widgets are mounted in the same AccessKit tree.
pub const DAILY_JOURNAL_DATE_NAV_AUTHOR_IDS: DateNavAuthorIds = DateNavAuthorIds {
    prev_day: "daily-journal-prev-day",
    next_day: "daily-journal-next-day",
    today: "daily-journal-today",
    calendar_toggle: "daily-journal-calendar-toggle",
    date_display: "daily-journal-date-display",
    calendar_grid: "daily-journal-calendar-grid",
    calendar_day_prefix: "daily-journal-calendar-day-",
};

/// The egui view over a [`DateNav`]: prev/next/today buttons, the current-date display, and a calendar
/// toggle that opens a 6×7 month grid popup. Borrows the nav by `&mut` so a click mutates it in place,
/// and returns a [`DateNavOutcome`] so the panel knows when to re-open the journal.
pub struct DateNavWidget<'a> {
    nav: &'a mut DateNav,
    palette: &'a HsPalette,
    author_ids: DateNavAuthorIds,
}

impl<'a> DateNavWidget<'a> {
    /// Build the widget over a borrowed nav + palette.
    pub fn new(nav: &'a mut DateNav, palette: &'a HsPalette) -> Self {
        Self {
            nav,
            palette,
            author_ids: JOURNAL_DATE_NAV_AUTHOR_IDS,
        }
    }

    /// Select the stable address set for this mounted surface.
    pub fn with_author_ids(mut self, author_ids: DateNavAuthorIds) -> Self {
        self.author_ids = author_ids;
        self
    }

    /// Render the header row, returning the navigation outcome. Each control carries a stable AccessKit
    /// author_id (AC-11) so a swarm agent drives date navigation by id.
    pub fn show(mut self, ui: &mut egui::Ui) -> DateNavOutcome {
        let mut outcome = DateNavOutcome::None;
        ui.horizontal(|ui| {
            // ← Previous day stays leftmost.
            let prev = ui.button("◀");
            accessibility::emit_interactive_node(ui.ctx(), prev.id, self.author_ids.prev_day);
            if prev.clicked() {
                outcome = DateNavOutcome::Navigated(self.nav.prev_day());
            }

            // WP-KERNEL-012 MT-143. The date DISPLAY is unbounded content ("Thursday, September 3,
            // 2026"), so laying it out left-to-right BEFORE the trailing controls let it consume the
            // row and pushed the buttons past the pane's right edge and UNDER the neighbouring pane.
            // MEASURED 2026-09-03 in the mounted 1100x760 harness: pane-a spanned x 228.0..444.0 while
            // journal-next-day rendered at 433.7..455.1 (half outside), journal-calendar-toggle at
            // 463.1..484.5 and journal-today at 492.5..535.6 (both ENTIRELY outside, inside pane-b's
            // 444.0..660.0). A click at the next-day node CENTRE (444.4, 285.5) therefore landed on
            // pane-b's rich-text editor, the navigation silently never happened, and the AccessKit
            // nodes still reported enabled, visible, correctly-bounded Buttons - so an agent could
            // address and "click" three controls that neither it nor an operator could actually reach.
            //
            // Same class as the MT-119 saved-search row and the MT-122 result-row badge, and the same
            // remedy: reserve the CONTROLS against the row's right edge first, then let the label
            // truncate into whatever remains. `right_to_left` places the first-added widget rightmost,
            // so the buttons are added in reverse visual order to preserve the operator-visible order
            // [◀] [date] [▶] [📅] [Today].
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // Today.
                let today = ui.button("Today");
                accessibility::emit_interactive_node(ui.ctx(), today.id, self.author_ids.today);
                if today.clicked() {
                    outcome = DateNavOutcome::Navigated(self.nav.jump_today());
                }

                // 📅 calendar toggle.
                let cal = ui.button("📅");
                accessibility::emit_interactive_node(
                    ui.ctx(),
                    cal.id,
                    self.author_ids.calendar_toggle,
                );
                if cal.clicked() {
                    self.nav.calendar_open = !self.nav.calendar_open;
                }

                // Next day →.
                let next = ui.button("▶");
                accessibility::emit_interactive_node(ui.ctx(), next.id, self.author_ids.next_day);
                if next.clicked() {
                    outcome = DateNavOutcome::Navigated(self.nav.next_day());
                }

                // The current-date display (an interactive label → addressable, and clicking it
                // toggles the calendar, mirroring the calendar-icon affordance for convenience). It
                // truncates into the width the controls left behind; egui's `show_tooltip_when_elided`
                // defaults to true and fires only when the galley was actually elided, so the full
                // date stays recoverable on hover EXACTLY when it is hidden.
                let display = self.nav.current_display();
                let date_resp = ui.add(
                    egui::Label::new(
                        egui::RichText::new(&display)
                            .color(self.palette.text)
                            .strong(),
                    )
                    .truncate()
                    .sense(egui::Sense::click()),
                );
                accessibility::emit_interactive_node(
                    ui.ctx(),
                    date_resp.id,
                    self.author_ids.date_display,
                );
                if date_resp.clicked() {
                    self.nav.calendar_open = !self.nav.calendar_open;
                }
            });
        });

        // The calendar popup (a fixed 6×7 month grid) when open.
        if self.nav.calendar_open {
            if let Some(picked) = self.render_calendar(ui) {
                self.nav.navigate_to(picked);
                outcome = DateNavOutcome::Navigated(picked);
            }
        }

        outcome
    }

    /// Render the 6×7 month-grid calendar popup. Returns `Some(date)` when a day is clicked. Allocates
    /// EXACTLY 6 rows (MC-004) so the popup never reflows between months; the current date + today are
    /// highlighted distinctly. Each day cell is an interactive AccessKit node (`journal-calendar-day-{n}`).
    fn render_calendar(&mut self, ui: &mut egui::Ui) -> Option<NaiveDate> {
        let mut picked = None;
        let cells = self.nav.month_grid();
        let month_label = self.nav.current.format("%B %Y").to_string();

        egui::Frame::popup(ui.style()).show(ui, |ui| {
            ui.set_max_width(260.0);
            ui.label(
                egui::RichText::new(&month_label)
                    .color(self.palette.text)
                    .strong(),
            );
            // Weekday header row (Sun..Sat).
            ui.horizontal(|ui| {
                for wd in ["Su", "Mo", "Tu", "We", "Th", "Fr", "Sa"] {
                    ui.add_sized(
                        egui::vec2(30.0, 18.0),
                        egui::Label::new(
                            egui::RichText::new(wd)
                                .color(self.palette.text_subtle)
                                .small(),
                        ),
                    );
                }
            });
            // EXACTLY 6 rows × 7 columns (MC-004): iterate the fixed 42-cell grid.
            egui::Grid::new(self.author_ids.calendar_grid)
                .num_columns(CALENDAR_COLS)
                .spacing(egui::vec2(2.0, 2.0))
                .show(ui, |ui| {
                    for (i, cell) in cells.iter().enumerate() {
                        match cell {
                            Some(date) => {
                                let is_current = self.nav.is_current(*date);
                                let is_today = self.nav.is_today(*date);
                                let mut text = egui::RichText::new(format!("{}", date.day()));
                                if is_current {
                                    // The displayed date: accent fill via a strong accent color.
                                    text = text.color(self.palette.accent).strong();
                                } else if is_today {
                                    text = text.color(self.palette.accent_soft).strong();
                                } else {
                                    text = text.color(self.palette.text);
                                }
                                let resp = ui.add_sized(
                                    egui::vec2(30.0, 24.0),
                                    egui::Button::new(text).frame(is_current || is_today),
                                );
                                accessibility::emit_interactive_node(
                                    ui.ctx(),
                                    resp.id,
                                    &format!(
                                        "{}{}",
                                        self.author_ids.calendar_day_prefix,
                                        date.day()
                                    ),
                                );
                                if resp.clicked() {
                                    picked = Some(*date);
                                }
                            }
                            None => {
                                // An out-of-month cell: blank, fixed size so the grid keeps its shape.
                                ui.add_sized(egui::vec2(30.0, 24.0), egui::Label::new(""));
                            }
                        }
                        if (i + 1) % CALENDAR_COLS == 0 {
                            ui.end_row();
                        }
                    }
                });
        });
        picked
    }
}

/// The AccessKit role for a date-nav control (a button). Exposed so the panel/tests can assert it.
pub const NAV_BUTTON_ROLE: accesskit::Role = accesskit::Role::Button;
