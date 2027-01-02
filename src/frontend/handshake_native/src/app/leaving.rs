//! Storing what is unsaved and ending the background work before the window goes.

use super::*;

impl HandshakeApp {
    /// Send the text that is not stored yet: the journal saves it, a note keeps it as its draft, and
    /// a new note is created with it. The tasks
    /// end with the answers.
    pub(super) fn send_unsaved_text(&mut self) -> Vec<tokio::task::JoinHandle<()>> {
        let mounted = self.editor_mounts.secondary.journal_slot.lock().ok().and_then(|slot| slot.clone());
        let mut sent = Vec::new();
        for journal in mounted.iter().chain(self.editor_mounts.secondary.calendar.left.values()) {
            sent.extend(journal.lock().unwrap_or_else(|e| e.into_inner()).send_unsaved_text());
        }
        for state in self.editor_mounts.rich_documents.states() {
            sent.extend(state.lock().unwrap_or_else(|e| e.into_inner()).send_waiting_draft());
        }
        sent.extend(self.send_unsaved_new_notes());
        sent
    }

    /// The last text and settings are stored before the app ends, or the time for them is over.
    pub(super) fn store_unsaved_text_before_exit(&mut self) {
        let mut sent = self.send_unsaved_text();
        // The settings get less time than the text: a backend that is gone must not hold the app open.
        if let (Some(choices), Some(runtime)) = (self.send_waiting_choices(), self.runtime_handle.as_ref()) {
            sent.push(runtime.spawn(async move {
                if tokio::time::timeout(CHOICES_WAIT, choices).await.is_err() {
                    tracing::warn!("the last settings were not answered by the backend before the app ended");
                }
            }));
        }
        if sent.is_empty() {
            return;
        }
        if let Some(rt) = &self.rt {
            let stored = rt.block_on(async {
                tokio::time::timeout(UNSAVED_TEXT_WAIT, wait_for_all(sent)).await.is_ok()
            });
            if !stored {
                tracing::warn!("the last text was not answered by the backend before the app ended");
            }
        }
    }

    pub(super) fn abort_and_drain_runtime_task<T>(
        rt: &tokio::runtime::Runtime,
        handle: tokio::task::JoinHandle<T>,
        timeout: std::time::Duration,
    ) {
        handle.abort();
        let _ = rt.block_on(async move { tokio::time::timeout(timeout, handle).await });
    }

    pub(super) fn drain_runtime_task<T>(
        rt: &tokio::runtime::Runtime,
        handle: tokio::task::JoinHandle<T>,
        timeout: std::time::Duration,
    ) {
        // Persistence work is loss-sensitive. In particular, aborting a queued `spawn_blocking` task
        // before it starts would discard the operator's settings/preference write. Give it the shared
        // teardown deadline, but never let a wedged transport freeze app destruction indefinitely.
        let _ = rt.block_on(async move { tokio::time::timeout(timeout, handle).await });
    }

    pub(super) fn shutdown_background_runtime_tasks(&mut self, deadline: std::time::Instant) {
        // The questions first: nothing waits for their answers any more.
        for task in [self.backend.task.take(), self.workspaces.list_task.take()].into_iter().flatten() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            Self::abort_and_drain_runtime_task(self.runtime(), task, remaining);
        }
        for task in std::mem::take(&mut self.settings.tasks) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            Self::drain_runtime_task(self.runtime(), task, remaining);
        }
        let tasks = std::mem::take(&mut self.layout.tasks);
        self.end_layout_requests(tasks, deadline.saturating_duration_since(Instant::now()));
    }

    pub(super) fn shutdown_runtime_once(&mut self) {
        if self.rt.is_none() {
            self.shutdown_mcp_server();
            return;
        }
        // A language server stops over its pipes, and these belong to the runtime.
        if let Some(host) = self.language_host.as_mut() {
            host.shutdown();
        }
        let runtime_deadline = std::time::Instant::now() + self.background_runtime_shutdown_timeout;
        self.shutdown_background_runtime_tasks(runtime_deadline);
        // The backend needs the live native channel to authenticate this last request.
        if let Some(rt) = self.rt.as_ref() {
            self.local_account.end_owned_session(&self.rich_doc_base_url, rt, runtime_deadline);
        }
        self.shutdown_mcp_server();
        if let Some(rt) = self.rt.take() {
            // Consuming the runtime is essential: Runtime's ordinary Drop waits indefinitely for
            // `spawn_blocking` tasks. Use the SAME aggregate deadline as every preceding drain.
            let remaining = runtime_deadline.saturating_duration_since(std::time::Instant::now());
            rt.shutdown_timeout(remaining);
        }
    }

    /// Drive the app's REAL `popout_manager` exactly as the immediate viewport callback does when the
    /// OS title-bar close button (`ViewportInfo::close_requested`) fires for a detached pop-out: mark
    /// the pane's pop-out `open = false`. The next `ui()` frame's `show_all` drain then removes the
    /// entry, so `is_popped_out(pane)` flips to `false` through the app's own update loop — not a
    /// throwaway manager. Mirrors the `close_requested -> request_close` wiring in
    /// [`PopOutManager::show_all`]; this is the OS-close driver seam (parallel to [`request_pop_out`],
    /// the pop-out driver seam) that lets a test or an out-of-process driver simulate the native close
    /// without a real winit window. Returns `true` if a pop-out existed for `pane_id`.
    ///
    /// [`request_pop_out`]: HandshakeApp::request_pop_out
    pub fn request_os_close(&mut self, pane_id: &PaneId) -> bool {
        self.popout_manager.request_os_close(pane_id)
    }
}
