//! Keeps the event loop's invisible window alive; only the main window closes Handshake.

pub fn keep_alive() {
    if !::event_window::keep_alive() {
        tracing::warn!("the event window was not found: a close sent to all windows can stop repaints");
    }
}
