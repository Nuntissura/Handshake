use std::sync::{Arc, MutexGuard};

use handshake_terminal_profiles::Launch;
use handshake_terminal_screen::{Options, Screen};
use reqwest::{Method, Url};
use serde_json::json;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

use crate::link::Backend;
use crate::{reader, Changed, Closing, Shared, State};

/// A new terminal of the signed-in person.
#[derive(Clone, Debug)]
pub struct Opening {
    pub workspace: String,
    /// An absolute name of a folder on the computer of the backend.
    pub folder: String,
    /// `None` leaves the shell to the backend.
    pub launch: Option<Launch>,
    /// Its rows and columns are the first size of the shell.
    pub screen: Options,
}

enum Ask {
    Keys(String),
    Size(u16, u16),
    Close,
}

/// Dropping it closes the shell too; [`Self::close`] tells when that is done.
pub struct OwnTerminal {
    shared: Shared,
    asks: UnboundedSender<Ask>,
    task: Closing,
}

impl OwnTerminal {
    /// Starts a shell. What goes wrong is in [`State::problem`].
    pub fn open(runtime: &tokio::runtime::Handle, backend: Backend, opening: Opening, changed: Changed) -> Self {
        let shared = Shared::new(Screen::new(opening.screen.clone()), false);
        let (asks, asked) = mpsc::unbounded_channel();
        // The reader may not keep the terminal open by holding on to this.
        let replies = asks.downgrade();
        let task = runtime.spawn(run(backend, opening, shared.clone(), asked, changed, move |text| {
            if let Some(asks) = replies.upgrade() {
                let _ = asks.send(Ask::Keys(text));
            }
        }));
        Self { shared, asks, task }
    }

    /// Hold it only as long as needed: new output waits for it.
    pub fn state(&self) -> MutexGuard<'_, State> {
        self.shared.lock()
    }

    /// Types for the person, in the order of the calls. Before the shell runs it is kept.
    pub fn send(&self, text: impl Into<String>) {
        let text = text.into();
        if !text.is_empty() {
            let _ = self.asks.send(Ask::Keys(text));
        }
    }

    pub fn resize(&self, rows: u16, columns: u16) {
        let (rows, columns) = (rows.clamp(2, 500), columns.clamp(10, 1000));
        {
            let mut state = self.shared.lock();
            if (state.screen.rows(), state.screen.columns()) == (usize::from(rows), usize::from(columns)) {
                return;
            }
            state.screen.resize(rows, columns);
        }
        let _ = self.asks.send(Ask::Size(rows, columns));
    }

    /// Ends the shell and everything it started.
    pub fn close(self) -> Closing {
        let _ = self.asks.send(Ask::Close);
        self.task
    }
}

async fn run(
    backend: Backend,
    opening: Opening,
    shared: Shared,
    mut asked: UnboundedReceiver<Ask>,
    changed: Changed,
    reply: impl Fn(String) + Send + 'static,
) {
    let fail = |text: String| {
        shared.lock().problem = Some(text);
        changed();
    };
    let terminal = match start(&backend, &opening).await {
        Ok(terminal) => terminal,
        Err(text) => return fail(text),
    };
    shared.lock().started = true;
    changed();
    let output = terminal.join("output");
    let reader =
        tokio::spawn(reader::read(backend.clone(), output, shared.clone(), Arc::clone(&changed), |_| {}, reply));
    let mut waiting = None;
    let mut failed_before = false;
    loop {
        let ask = match waiting.take() {
            Some(ask) => Some(ask),
            None => asked.recv().await,
        };
        let sent = match ask {
            Some(Ask::Keys(mut text)) => {
                // Keys that piled up go in one request.
                while let Ok(next) = asked.try_recv() {
                    match next {
                        Ask::Keys(more) => text.push_str(&more),
                        other => {
                            waiting = Some(other);
                            break;
                        }
                    }
                }
                backend.send(Method::POST, terminal.join("input"), Some(json!({ "text": text }))).await
            }
            Some(Ask::Size(mut rows, mut columns)) => {
                // Of several sizes only the last one counts.
                while let Ok(next) = asked.try_recv() {
                    match next {
                        Ask::Size(newer_rows, newer_columns) => (rows, columns) = (newer_rows, newer_columns),
                        other => {
                            waiting = Some(other);
                            break;
                        }
                    }
                }
                backend.send(Method::POST, terminal.join("size"), Some(json!({"rows": rows, "cols": columns}))).await
            }
            Some(Ask::Close) | None => break,
        };
        match sent {
            // Keys sent after the shell ended are not a fault.
            Err(failure) if shared.lock().exit_code.is_none() => {
                failed_before = true;
                fail(failure.text);
            }
            Ok(_) if failed_before => {
                failed_before = false;
                shared.lock().problem = None;
                changed();
            }
            _ => {}
        }
    }
    reader.abort();
    // When this does not arrive, the backend ends the shell itself because nobody reads it any more.
    let _ = backend.send(Method::DELETE, terminal.0, None).await;
}

struct Address(Url);

impl Address {
    fn join(&self, part: &str) -> Url {
        let mut url = self.0.clone();
        if let Ok(mut parts) = url.path_segments_mut() {
            parts.push(part);
        }
        url
    }
}

async fn start(backend: &Backend, opening: &Opening) -> Result<Address, String> {
    let terminals = ["workspaces", &opening.workspace, "terminals"];
    let mut body = json!({"cwd": opening.folder, "rows": opening.screen.rows, "cols": opening.screen.columns});
    if let Some(launch) = &opening.launch {
        body["shell"] = json!(launch);
    }
    let answer = backend
        .send(Method::POST, backend.url(&terminals)?, Some(body))
        .await
        .map_err(|failure| failure.text)?
        .unwrap_or_default();
    let id = answer["terminal_id"].as_str().ok_or("the backend named no terminal")?;
    let address = Address(backend.url(&[terminals[0], terminals[1], terminals[2], id])?);
    // A backend that does not know profiles starts its own shell without saying so.
    if opening.launch.as_ref().is_some_and(|launch| answer["program"].as_str() != Some(&launch.program)) {
        let _ = backend.send(Method::DELETE, address.0, None).await;
        return Err("this backend cannot start the chosen shell yet; choose the default one".to_owned());
    }
    Ok(address)
}
