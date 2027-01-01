use std::sync::{Arc, Mutex, MutexGuard};

use handshake_terminal_handover::{Handover, Hands, Holder, Phase, Refusal, Request, Rights};
use handshake_terminal_screen::{Options, Screen};
use reqwest::{Method, Url};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

use crate::link::{Backend, Failure};
use crate::{reader, Changed, Closing, Shared, State};

/// A terminal in which a model works.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ModelTerminalInfo {
    pub terminal_id: String,
    pub title: String,
    /// The model that works in it, by name.
    pub model: String,
    pub rows: u16,
    pub cols: u16,
    pub rights: Rights,
    pub hands: Hands,
    #[serde(default)]
    pub exit_code: Option<i64>,
}

/// The terminals of models in a workspace that this person may watch.
pub async fn model_terminals(backend: &Backend, workspace: &str) -> Result<Vec<ModelTerminalInfo>, String> {
    let url = backend.url(&["workspaces", workspace, "model-terminals"])?;
    let answer = backend.send(Method::GET, url, None).await.map_err(|failure| failure.text)?.unwrap_or_default();
    let mut found: Vec<ModelTerminalInfo> = serde_json::from_value(answer["terminals"].clone())
        .map_err(|_| "the list of terminals cannot be read".to_owned())?;
    found.retain(|terminal| terminal.rights.watch);
    Ok(found)
}

enum Ask {
    /// With the turn in which it was typed.
    Keys(u64, String),
    Hands(Request),
    Close,
}

/// A watched terminal. Dropping it gives the terminal back too; [`Self::close`] tells when that is done.
pub struct ModelTerminal {
    shared: Shared,
    handover: Arc<Mutex<Handover>>,
    asks: UnboundedSender<Ask>,
    task: Closing,
}

fn lock(handover: &Mutex<Handover>) -> MutexGuard<'_, Handover> {
    handover.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The part of an answer that tells about hands and rights.
#[derive(Deserialize)]
struct Told {
    hands: Hands,
    rights: Rights,
}

impl ModelTerminal {
    /// Only watching. `screen` gives the settings; the size is that of the model's terminal.
    pub fn watch(
        runtime: &tokio::runtime::Handle,
        backend: Backend,
        workspace: &str,
        info: &ModelTerminalInfo,
        mut screen: Options,
        changed: Changed,
    ) -> Result<Self, Refusal> {
        let handover = Arc::new(Mutex::new(Handover::watch(info.rights, info.hands.clone())?));
        (screen.rows, screen.columns) = (info.rows, info.cols);
        let shared = Shared::new(Screen::new(screen), true);
        let (asks, asked) = mpsc::unbounded_channel();
        let url = backend.url(&["workspaces", workspace, "model-terminals", &info.terminal_id]);
        let link = Link { backend, shared: shared.clone(), handover: handover.clone(), changed };
        let replies = asks.downgrade();
        let task = runtime.spawn(async move {
            match url {
                Ok(url) => run(link, url, replies, asked).await,
                Err(text) => link.fail(text),
            }
        });
        Ok(Self { shared, handover, asks, task })
    }

    /// Hold it only as long as needed: new output waits for it.
    pub fn state(&self) -> MutexGuard<'_, State> {
        self.shared.lock()
    }

    pub fn phase(&self) -> Phase {
        lock(&self.handover).phase()
    }

    pub fn holder(&self) -> Holder {
        lock(&self.handover).holder().clone()
    }

    pub fn rights(&self) -> Rights {
        lock(&self.handover).rights()
    }

    /// Asks for the terminal. Typing is possible once [`Self::phase`] is `Holding`.
    pub fn take_over(&self) -> Result<(), Refusal> {
        let request = lock(&self.handover).take_over()?;
        let _ = self.asks.send(Ask::Hands(request));
        Ok(())
    }

    /// Typing stops at once; the model goes on when the backend has confirmed it.
    pub fn give_back(&self) {
        if let Some(request) = lock(&self.handover).give_back() {
            let _ = self.asks.send(Ask::Hands(request));
        }
    }

    /// Types for the person. False when they do not hold the terminal; then nothing is sent.
    pub fn send(&self, text: impl Into<String>) -> bool {
        let handover = lock(&self.handover);
        let (Some(turn), text) = (handover.may_type(), text.into()) else {
            return false;
        };
        if !text.is_empty() {
            let _ = self.asks.send(Ask::Keys(turn, text));
        }
        true
    }

    /// Stops watching, and gives the terminal back first if this person holds it. The model's shell goes on.
    pub fn close(self) -> Closing {
        let _ = self.asks.send(Ask::Close);
        self.task
    }
}

struct Link {
    backend: Backend,
    shared: Shared,
    handover: Arc<Mutex<Handover>>,
    changed: Changed,
}

impl Link {
    fn fail(&self, text: String) {
        self.shared.lock().problem = Some(text);
        (self.changed)();
    }

    fn at(url: &Url, part: &str) -> Url {
        let mut url = url.clone();
        if let Ok(mut parts) = url.path_segments_mut() {
            parts.push(part);
        }
        url
    }

    async fn ask(&self, url: &Url, request: Request) -> Result<Option<Value>, Failure> {
        let (part, turn) = match request {
            Request::TakeOver { turn } => ("take-over", turn),
            Request::GiveBack { turn } => ("give-back", turn),
        };
        self.backend.send(Method::POST, Self::at(url, part), Some(json!({ "turn": turn }))).await
    }

    /// Carries out a change of hands, and what follows from the answer.
    async fn change_hands(&self, url: &Url, request: Request) {
        let mut next = Some(request);
        while let Some(request) = next.take() {
            match self.ask(url, request).await {
                Ok(answer) => match answer.and_then(|answer| Hands::deserialize(&answer["hands"]).ok()) {
                    Some(hands) => {
                        next = lock(&self.handover).answered(hands);
                        self.shared.lock().problem = None;
                    }
                    None => {
                        lock(&self.handover).failed();
                        self.fail("the backend did not say who has the terminal now".to_owned());
                    }
                },
                Err(failure) => {
                    lock(&self.handover).failed();
                    self.fail(failure.text);
                }
            }
        }
        (self.changed)();
    }
}

async fn run(link: Link, url: Url, asks: mpsc::WeakUnboundedSender<Ask>, mut asked: UnboundedReceiver<Ask>) {
    let (handover, for_hands, changed) = (link.handover.clone(), asks.clone(), link.changed.clone());
    let (size, from_reply) = (link.shared.clone(), link.handover.clone());
    let told = move |answer: &Value| {
        let Ok(told) = Told::deserialize(answer) else {
            return;
        };
        let (requests, moved) = {
            let mut handover = lock(&handover);
            let before = handover.phase();
            let requests = [handover.set_rights(told.rights), handover.observe(told.hands)];
            (requests, handover.phase() != before)
        };
        // Outside the lock: the host may ask for the phase at once.
        if moved {
            changed();
        }
        for request in requests.into_iter().flatten() {
            if let Some(asks) = for_hands.upgrade() {
                let _ = asks.send(Ask::Hands(request));
            }
        }
        // The model's terminal decides the size; a watcher never changes it.
        let side = |name: &str| answer[name].as_u64().and_then(|value| u16::try_from(value).ok());
        if let (Some(rows), Some(columns)) = (side("rows"), side("cols")) {
            size.lock().screen.resize(rows, columns);
        }
    };
    // A watcher's terminal answers no program: the model's own does.
    let reply = move |text: String| {
        if let (Some(turn), Some(asks)) = (lock(&from_reply).may_type(), asks.upgrade()) {
            let _ = asks.send(Ask::Keys(turn, text));
        }
    };
    let output = Link::at(&url, "output");
    let reader = tokio::spawn(reader::read(
        link.backend.clone(),
        output,
        link.shared.clone(),
        link.changed.clone(),
        told,
        reply,
    ));
    while let Some(ask) = asked.recv().await {
        match ask {
            // What was typed in an earlier turn is not sent any more.
            Ask::Keys(turn, text) => {
                if lock(&link.handover).may_type() != Some(turn) {
                    continue;
                }
                let body = json!({ "turn": turn, "text": text });
                match link.backend.send(Method::POST, Link::at(&url, "input"), Some(body)).await {
                    Ok(_) => link.shared.lock().problem = None,
                    Err(failure) => link.fail(failure.text),
                }
            }
            Ask::Hands(request) => link.change_hands(&url, request).await,
            Ask::Close => break,
        }
    }
    reader.abort();
    let request = lock(&link.handover).give_back();
    if let Some(request) = request {
        // When this does not arrive, the backend gives the terminal back because its holder no longer reads it.
        link.change_hands(&url, request).await;
    }
}
