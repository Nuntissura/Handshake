use crate::page::{bad, good, unknown, Line};

/// How the crash watcher of this window does. Only with [`Watcher::Off`] nothing is recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Watcher {
    /// No watcher runs.
    Off,
    /// One runs, but it did not answer at the start.
    Unconfirmed,
    /// Nobody is signed in, or no workspace is open.
    SignedOut,
    Connecting,
    /// The backend has accepted it, and takes the reports of earlier runs.
    Connected,
    /// None was chosen for this workspace before Handshake started.
    NoWorkProfile,
    WorkProfileDoesNotFit,
    NoRight,
    /// Only the watcher of a new start can be connected.
    NeedsRestart,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Watching {
    pub watcher: Watcher,
    /// A crash leaves the memory of Handshake in a file.
    pub dumps: bool,
}

const CRASHES: &str = "Crashes and freezes";
const DUMPS: &str = "Memory dump at a crash";
/// The backend does not take the reports, so nobody is told.
const ONLY_HERE: &str = "recorded on this computer only";

pub(crate) fn lines(watching: Option<Watching>) -> Vec<Line> {
    let Some(Watching { watcher, dumps }) = watching else { return vec![unknown(CRASHES)] };
    let line = match watcher {
        Watcher::Off => {
            let advice = "The crash watcher does not run. Save your work, close Handshake and start it again.";
            return vec![bad(CRASHES, "off: nothing is recorded", advice)];
        }
        Watcher::Unconfirmed => bad(
            CRASHES,
            "not certain",
            "The crash watcher runs, but did not answer. Save your work, close Handshake and start it again.",
        ),
        Watcher::SignedOut => good(CRASHES, "recorded; you are told after signing in"),
        Watcher::Connecting => good(CRASHES, "recorded; connecting with the backend"),
        Watcher::Connected => good(CRASHES, "recorded; you are told after the next sign-in"),
        Watcher::NoWorkProfile => bad(
            CRASHES,
            ONLY_HERE,
            "You are not told of them: this workspace had no work profile when Handshake started. Choose one in Settings > Work profiles, then close Handshake and start it again.",
        ),
        Watcher::WorkProfileDoesNotFit => bad(
            CRASHES,
            ONLY_HERE,
            "You are not told of them: the chosen work profile cannot be used. Choose another in Settings > Work profiles, then close Handshake and start it again.",
        ),
        Watcher::NoRight => bad(
            CRASHES,
            ONLY_HERE,
            "You are not told of them: this sign-in has no right to it in this workspace. Handshake asks again every minute.",
        ),
        Watcher::NeedsRestart => bad(CRASHES, ONLY_HERE, "You are not told of them. Save your work, close Handshake and start it again."),
    };
    let dump = if dumps {
        good(DUMPS, "written")
    } else {
        bad(DUMPS, "not written", "A crash is recorded without the memory of Handshake. A new start of Handshake may help.")
    };
    vec![line, dump]
}
