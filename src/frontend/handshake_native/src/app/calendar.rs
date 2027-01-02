//! Between the calendar crate and the egui host, and the day that all journal tabs show.

use std::collections::HashMap;
use std::sync::{mpsc, Arc, Mutex};

use handshake_app_state_calendar::{Answer, Calendar, CalendarDay, DayNote, DocId, Inputs, News};
use handshake_backend_calendar::CalendarBackend;

use super::{page_of, HandshakeApp, PaneType, TabBarState, TabState};
use crate::event_emitter::{dispatch_event_from_frame, native_editor_actor_id, NativeEditorEvent};
use crate::graph::daily_journal_panel::DailyJournalEvent;
use crate::rich_editor::daily_notes::date_nav::{today_in_timezone_at, DateNav};
use crate::rich_editor::daily_notes::journal_panel::JournalPanelState;
use crate::rich_editor::daily_notes::journal_store::{self, JournalState};

const PANE: &str = "pane-daily-journal";
/// A journal tab's content id is this and the day it shows.
const JOURNAL_CONTENT: &str = "journal:";

pub(super) fn journal_content_id(day: chrono::NaiveDate) -> String {
    format!("{JOURNAL_CONTENT}{}", day.format("%Y-%m-%d"))
}

pub(super) struct CalendarHost {
    pub(super) day: Arc<Mutex<CalendarDay>>,
    pub(super) events: Arc<Mutex<Vec<DailyJournalEvent>>>,
    state: Calendar,
    /// Of the journal that is mounted.
    workspace: Option<String>,
    /// The journals of the workspaces that were left in this login, with any text that is not stored yet.
    pub(super) left: HashMap<String, Arc<Mutex<JournalPanelState>>>,
    sender: mpsc::Sender<Answer>,
    answers: mpsc::Receiver<Answer>,
}

impl Default for CalendarHost {
    fn default() -> Self {
        let (sender, answers) = mpsc::channel();
        Self {
            day: Arc::new(Mutex::new(CalendarDay::new(DateNav::today_now()))),
            events: Arc::default(),
            state: Calendar::default(),
            workspace: None,
            left: HashMap::new(),
            sender,
            answers,
        }
    }
}

impl CalendarHost {
    fn day(&self) -> std::sync::MutexGuard<'_, CalendarDay> {
        self.day.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn show(&mut self, date: chrono::NaiveDate) {
        self.state.show(&mut self.day.lock().unwrap_or_else(|error| error.into_inner()), date);
    }
}

impl HandshakeApp {
    /// In the zone that the settings name. Returns it, for who opens a journal now.
    pub(super) fn sync_calendar_today(&self) -> chrono::NaiveDate {
        let now = chrono::Utc::now();
        let Ok(today) = today_in_timezone_at(now, &self.settings.state.current.calendar_view_tzid) else {
            return now.date_naive();
        };
        self.editor_mounts.secondary.calendar.day().nav.today = today;
        if let Some(journal) = self.mounted_journal() {
            journal.lock().unwrap_or_else(|e| e.into_inner()).nav.today = today;
        }
        today
    }

    /// The editor of the journal moves along, unless it still belongs to another workspace.
    pub(super) fn show_journal_day(&mut self, date: chrono::NaiveDate) {
        let bound_here = self.editor_mounts.secondary.calendar.workspace.as_deref() == Some(self.active_project_id.as_str());
        if let Some(journal) = self.mounted_journal().filter(|_| bound_here) {
            let mut journal = journal.lock().unwrap_or_else(|e| e.into_inner());
            journal.nav.navigate_to(date);
            journal.open_current();
        }
        self.editor_mounts.secondary.calendar.show(date);
    }

    /// The journal tabs name the day that is shown, so that a kept tab shows it again. There is one day for
    /// all of them, so a pane has one journal tab.
    pub(super) fn name_journal_tabs(&mut self) {
        let day = self.editor_mounts.secondary.calendar.day().nav.current;
        let content = journal_content_id(day);
        let label = format!("Journal {}", day.format("%Y-%m-%d"));
        for bar in self.tab_bar_states.values_mut() {
            let mut renamed = false;
            for tab in &mut bar.tabs {
                // A journal tab that shows something else by its id is left as it is.
                if tab.pane_type == PaneType::LoomDailyJournal
                    && tab.content_id.as_deref().map_or(true, |id| id.starts_with(JOURNAL_CONTENT))
                    && (tab.content_id.as_deref() != Some(content.as_str())
                        || tab.label_override.as_deref() != Some(label.as_str()))
                {
                    tab.content_id = Some(content.clone());
                    tab.label_override = Some(label.clone());
                    renamed = true;
                }
            }
            if renamed {
                bar.retype_tabs(page_of);
            }
        }
    }

    /// The day of the journal tab of a restored layout: the one in front counts.
    pub(super) fn kept_journal_day(&self) -> Option<chrono::NaiveDate> {
        let day_of = |tab: &TabState| -> Option<chrono::NaiveDate> {
            let day = tab.content_id.as_deref()?.strip_prefix(JOURNAL_CONTENT)?;
            chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()
                .filter(|_| tab.pane_type == PaneType::LoomDailyJournal)
        };
        let in_front = |bar: &TabBarState| bar.tabs.get(bar.active_index).and_then(day_of);
        self.active_pane.as_ref().and_then(|pane| self.tab_bar_states.get(pane)).and_then(in_front)
            .or_else(|| self.tab_bar_states.values().find_map(in_front))
            .or_else(|| self.tab_bar_states.values().flat_map(|bar| &bar.tabs).find_map(day_of))
    }

    pub(super) fn drive_journal_and_calendar(&mut self, ctx: &egui::Context, workspace: &str) {
        if let Some(journal) = self.mounted_journal() {
            journal.lock().unwrap_or_else(|e| e.into_inner()).save_when_hidden();
        }
        // Opening the day creates its block, so a tab behind another one opens nothing.
        if !self.is_shown(&PaneType::LoomDailyJournal) {
            return;
        }
        let Some(runtime) = self.runtime_handle.clone() else { return };
        let today = self.sync_calendar_today();
        let journal = match self.mounted_journal() {
            Some(journal) if self.editor_mounts.secondary.calendar.workspace.as_deref() == Some(workspace) => journal,
            _ => {
                self.bind_journal(workspace, today, &runtime);
                ctx.request_repaint();
                return;
            }
        };
        // The header of the editor has its own buttons for the day.
        let edited_day = journal.lock().unwrap_or_else(|e| e.into_inner()).nav.current;
        let calendar = &mut self.editor_mounts.secondary.calendar;
        if calendar.day().nav.current != edited_day {
            calendar.show(edited_day);
        }
        self.wire_journal_editor(ctx, &runtime);

        let note = {
            let journal = journal.lock().unwrap_or_else(|e| e.into_inner());
            match &journal.store.state {
                JournalState::Ready(ready) if ready.date == edited_day.format("%Y-%m-%d").to_string() => {
                    let document = ready.block.document_id.clone().unwrap_or_else(|| ready.block.block_id.clone());
                    DayNote::Open { document: DocId(document), opened: journal.store.generation }
                }
                JournalState::Error { .. } => DayNote::Failed,
                _ => DayNote::Waiting,
            }
        };
        let inputs = Inputs { workspace, zone: &self.settings.state.current.calendar_view_tzid, note };
        let calendar = &mut self.editor_mounts.secondary.calendar;
        let answers = calendar.answers.try_iter().collect();
        let update = {
            let mut day = calendar.day.lock().unwrap_or_else(|error| error.into_inner());
            calendar.state.update(&mut day, inputs, answers)
        };
        if let Some(ask) = update.ask {
            let backend = CalendarBackend::new(self.rich_doc_base_url.clone(), self.local_account.context().cloned());
            let (sender, wake) = (self.editor_mounts.secondary.calendar.sender.clone(), ctx.clone());
            runtime.spawn(async move {
                let _ = sender.send(backend.ask(ask).await);
                wake.request_repaint();
            });
        }
        for news in update.news {
            let (actor, workspace) = (native_editor_actor_id(PANE), workspace.to_owned());
            let event = match news {
                News::Bound { date, document, event_id } => {
                    NativeEditorEvent::calendar_event_bound(date.to_string(), document.0, event_id, PANE, actor, workspace)
                }
                News::Edited { event_id, span_id, documents } => {
                    NativeEditorEvent::activity_span_correlated(event_id, span_id, documents, PANE, actor, workspace)
                }
            };
            dispatch_event_from_frame(ctx, event);
        }
        if update.changed {
            ctx.request_repaint();
        }
    }

    /// The journal of this workspace, on the day that the calendar shows. The one before is kept with its text.
    fn bind_journal(&mut self, workspace: &str, today: chrono::NaiveDate, runtime: &tokio::runtime::Handle) {
        let calendar = &mut self.editor_mounts.secondary.calendar;
        let date = calendar.day().nav.current;
        calendar.show(date);
        let journal = calendar.left.remove(workspace).unwrap_or_else(|| {
            let store = journal_store::production_with_account(
                workspace.to_owned(),
                runtime.clone(),
                &self.rich_doc_base_url,
                self.local_account.context().cloned(),
            );
            Arc::new(Mutex::new(JournalPanelState::new(store, DateNav::new(date, today))))
        });
        {
            let mut state = journal.lock().unwrap_or_else(|e| e.into_inner());
            state.nav.navigate_to(date);
            state.open_current();
            // Texts of a workspace that was closed meanwhile were refused; now they can be stored.
            state.store.save_kept_texts();
        }
        let slot = &self.editor_mounts.secondary.journal_slot;
        let left = slot.lock().unwrap_or_else(|e| e.into_inner()).replace(journal);
        let calendar = &mut self.editor_mounts.secondary.calendar;
        if let (Some(left), Some(left_workspace)) = (left, calendar.workspace.take()) {
            // Without a separate opening of the workspace nothing has sent its last text yet.
            left.lock().unwrap_or_else(|e| e.into_inner()).send_unsaved_text();
            calendar.left.insert(left_workspace, left);
        }
        calendar.workspace = Some(workspace.to_owned());
    }
}
