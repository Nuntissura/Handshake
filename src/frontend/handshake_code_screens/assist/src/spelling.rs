//! The spelling check on a thread of its own, for all texts of the window.

use std::ops::Range;
use std::sync::{mpsc, Arc};

use handshake_code_editor_spelling::{Language, OwnWords, Speller};

use crate::Wake;

/// How many words are proposed for an unknown one.
const PROPOSED: usize = 8;

enum Job {
    Check { document: u64, revision: u64, text: String, parts: Vec<Range<usize>> },
    Suggest(String),
}

/// What the thread found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unknown {
    /// The unknown words of this revision of a text, as bytes. Of an older revision they are of no use.
    Words { document: u64, revision: u64, words: Vec<Range<usize>> },
    /// Words that may have been meant, the best ones first.
    Meant { word: String, proposed: Vec<String> },
    /// The word lists cannot be used.
    Failed(String),
}

/// Ends its thread when it is dropped. Another choice of languages needs a new one.
pub struct Spelling {
    jobs: mpsc::Sender<Job>,
    found: mpsc::Receiver<Unknown>,
}

fn is_overtaken(job: &Job, later: &[Job]) -> bool {
    let Job::Check { document, .. } = job else { return false };
    later.iter().any(|later| matches!(later, Job::Check { document: other, .. } if other == document))
}

impl Spelling {
    /// `own` are the words of the account. After one is added, check the texts again.
    pub fn new(languages: Vec<Language>, own: Arc<dyn OwnWords + Send + Sync>, wake: Wake) -> Result<Self, String> {
        let (jobs, waiting) = mpsc::channel::<Job>();
        let (send, found) = mpsc::channel();
        let work = move || {
            let tell = |found| {
                let _ = send.send(found);
                wake();
            };
            let speller = match Speller::load(&languages) {
                Ok(speller) => speller,
                Err(error) => return tell(Unknown::Failed(error)),
            };
            while let Ok(first) = waiting.recv() {
                let jobs: Vec<Job> = std::iter::once(first).chain(waiting.try_iter()).collect();
                for (index, job) in jobs.iter().enumerate() {
                    if is_overtaken(job, &jobs[index + 1..]) {
                        continue;
                    }
                    tell(match job {
                        Job::Check { document, revision, text, parts } => Unknown::Words {
                            document: *document,
                            revision: *revision,
                            words: speller.check(text, parts, &*own),
                        },
                        Job::Suggest(word) => {
                            Unknown::Meant { word: word.clone(), proposed: speller.suggest(word, PROPOSED) }
                        }
                    });
                }
            }
        };
        std::thread::Builder::new()
            .name("spelling".to_owned())
            .spawn(work)
            .map_err(|error| format!("The spelling cannot be checked: {error}"))?;
        Ok(Self { jobs, found })
    }

    /// Checks these parts of a text: the comments and strings of code, or the whole of a text. An earlier question
    /// about the same `document` that still waits is dropped.
    pub fn check(&self, document: u64, revision: u64, text: String, parts: Vec<Range<usize>>) {
        let _ = self.jobs.send(Job::Check { document, revision, text, parts });
    }

    pub fn suggest(&self, word: &str) {
        let _ = self.jobs.send(Job::Suggest(word.to_owned()));
    }

    /// What was found since the last time.
    pub fn take(&self) -> impl Iterator<Item = Unknown> + '_ {
        self.found.try_iter()
    }
}
