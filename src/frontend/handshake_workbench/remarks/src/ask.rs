use serde::Deserialize;
use serde_json::{json, Value};

use crate::{On, Place, Thread};

/// What can be asked about the remarks on one file or note. Every answer is read with [`threads`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ask {
    List,
    Begin { place: Place, text: String },
    Answer { thread: String, text: String },
    Change { remark: String, text: String },
    TakeAway { remark: String },
    Resolve { thread: String, resolved: bool },
    /// Where the lines of these threads are in the text that was saved.
    Place(Vec<(String, Place)>),
}

impl Ask {
    /// The path and the body of a POST to the backend.
    pub fn request(&self, workspace: &str, on: &On) -> (String, Value) {
        let (name, mut body) = match self {
            Self::List => ("list", json!({})),
            Self::Begin { place, text } => ("begin", json!({"place": place, "text": text})),
            Self::Answer { thread, text } => ("answer", json!({"thread": thread, "text": text})),
            Self::Change { remark, text } => ("change", json!({"remark": remark, "text": text})),
            Self::TakeAway { remark } => ("take-away", json!({"remark": remark})),
            Self::Resolve { thread, resolved } => ("resolve", json!({"thread": thread, "resolved": resolved})),
            Self::Place(places) => {
                let places = places.iter().map(|(thread, place)| json!({"thread": thread, "place": place}));
                ("place", json!({"places": places.collect::<Vec<_>>()}))
            }
        };
        body["on"] = json!(on);
        (path(workspace, name), body)
    }
}

fn path(workspace: &str, name: &str) -> String {
    format!("/workspaces/{workspace}/remarks/{name}")
}

/// Every thread of the workspace, for a person. The answer is read with [`threads`].
pub fn all(workspace: &str) -> (String, Value) {
    (path(workspace, "all"), json!({}))
}

/// A file or folder got another name. There is no answer but that it was done.
pub fn moved(workspace: &str, from: &On, to: &str) -> (String, Value) {
    (path(workspace, "move"), json!({"on": from, "to": to}))
}

/// The threads in an answer of the backend.
pub fn threads(answer: Value) -> Result<Vec<Thread>, String> {
    #[derive(Deserialize)]
    struct Answer {
        threads: Vec<Thread>,
    }
    let answer: Answer = serde_json::from_value(answer).map_err(|error| format!("The remarks cannot be read: {error}"))?;
    Ok(answer.threads)
}
