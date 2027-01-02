//! The line to the backend: what goes out, what comes in, and opening again after it was broken.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use handshake_note_interface::NoteId;
use handshake_note_sync::wire::{Open, Request, Send as Requests, Wait};

use crate::keeper::{Outgoing, ToKeeper};
use crate::{Broken, Link, Said, ToWindow};

/// From here on the person is told that saving does not work.
const PATIENCE: Duration = Duration::from_secs(10);
/// Before trying again; it grows while the line stays broken.
const PAUSE: (Duration, Duration) = (Duration::from_millis(500), Duration::from_secs(5));
/// Requests in one message, so that a long time without a connection does not end in one that is too large.
const AT_ONCE: usize = 256;

const SENDER: usize = 0;
const LISTENER: usize = 1;

struct Line {
    link: Arc<dyn Link>,
    note: NoteId,
    window: u64,
    keeper: mpsc::Sender<ToKeeper>,
    to_window: ToWindow,
    /// How many times the window was opened again, and what was safe the last time.
    again: Mutex<(u64, u64)>,
    /// For the sender and for the listener.
    broken_since: Mutex<[Option<Instant>; 2]>,
    /// The window is closed and everything is sent, or nothing helps any more.
    over: AtomicBool,
}

pub(crate) fn start(
    link: Arc<dyn Link>,
    note: NoteId,
    window: u64,
    keeper: mpsc::Sender<ToKeeper>,
    to_window: ToWindow,
) -> mpsc::Sender<Outgoing> {
    let (out, requests) = mpsc::channel();
    let line = Arc::new(Line {
        link,
        note,
        window,
        keeper,
        to_window,
        again: Mutex::default(),
        broken_since: Mutex::default(),
        over: AtomicBool::new(false),
    });
    let sender = line.clone();
    std::thread::spawn(move || {
        sender.send_all(requests);
        sender.over.store(true, Ordering::Release);
        sender.link.close(&sender.note, sender.window);
    });
    std::thread::spawn(move || line.listen());
    out
}

impl Line {
    fn send_all(&self, from_keeper: mpsc::Receiver<Outgoing>) {
        // Not safe yet, each with the last action of the window that is in it.
        let mut waiting: VecDeque<(Request, u64)> = VecDeque::new();
        let mut number = 0;
        let mut round = 0;
        let mut add = |waiting: &mut VecDeque<(Request, u64)>, outgoing: Outgoing| {
            number += 1;
            waiting.push_back((Request { number, what: outgoing.what }, outgoing.made));
        };
        loop {
            if waiting.is_empty() {
                let Ok(outgoing) = from_keeper.recv() else { return };
                add(&mut waiting, outgoing);
            }
            while let Ok(outgoing) = from_keeper.try_recv() {
                add(&mut waiting, outgoing);
            }
            let requests = Requests { requests: waiting.iter().take(AT_ONCE).map(|own| own.0.clone()).collect() };
            let saved = match self.link.send(&self.note, self.window, &requests) {
                Ok(sent) => sent.saved,
                Err(broken) => match self.repair(SENDER, broken, &mut round) {
                    Some(saved) => saved,
                    None => return,
                },
            };
            let mut made = None;
            while waiting.front().is_some_and(|own| own.0.number <= saved) {
                made = waiting.pop_front().map(|own| own.1);
            }
            if let Some(made) = made {
                self.works(SENDER);
                self.to_window.say(Said::Saved(made));
            }
        }
    }

    fn listen(&self) {
        let (mut after, mut round) = (0, 0);
        while !self.over.load(Ordering::Acquire) {
            match self.link.wait(&self.note, self.window, &Wait { after }) {
                Ok(news) => {
                    self.works(LISTENER);
                    for remote in news.news {
                        after = remote.number;
                        let message = ToKeeper::Remote { update: remote.update.0, by: Some(remote.by) };
                        if self.keeper.send(message).is_err() {
                            break;
                        }
                    }
                }
                Err(_) if self.over.load(Ordering::Acquire) => return,
                Err(broken) => {
                    let before = round;
                    if self.repair(LISTENER, broken, &mut round).is_none() {
                        return;
                    }
                    if round != before {
                        after = 0;
                    }
                }
            }
        }
    }

    /// Waits or opens again. Gives the last own request that is known to be safe, or nothing when it is over.
    fn repair(&self, side: usize, broken: Broken, round: &mut u64) -> Option<u64> {
        match broken {
            Broken::Refused(why) => {
                self.over.store(true, Ordering::Release);
                self.to_window.say(Said::Trouble(Some(why)));
                None
            }
            Broken::Away(why) => {
                let broken = self.does_not_work(side, &why);
                std::thread::sleep((broken / 4).clamp(PAUSE.0, PAUSE.1));
                Some(0)
            }
            Broken::Gone => {
                // Sender and listener both notice; the first one opens again, for both.
                let mut again = self.again.lock().unwrap_or_else(PoisonError::into_inner);
                if again.0 == *round {
                    match self.link.open(&self.note, &Open { again: Some(self.window) }) {
                        Ok(opened) if opened.window != self.window => {
                            drop(again);
                            let why = "Another login works in this window now. Open the note again.";
                            return self.repair(side, Broken::Refused(why.to_owned()), round);
                        }
                        Ok(opened) => {
                            let _ = self.keeper.send(ToKeeper::Remote { update: opened.state.0, by: None });
                            *again = (again.0 + 1, opened.saved);
                        }
                        Err(Broken::Refused(why)) => {
                            drop(again);
                            return self.repair(side, Broken::Refused(why), round);
                        }
                        Err(Broken::Gone) => {
                            drop(again);
                            return self.repair(
                                side,
                                Broken::Away("The note cannot be opened again.".to_owned()),
                                round,
                            );
                        }
                        Err(Broken::Away(why)) => {
                            drop(again);
                            return self.repair(side, Broken::Away(why), round);
                        }
                    }
                }
                *round = again.0;
                Some(again.1)
            }
        }
    }

    fn works(&self, side: usize) {
        let mut since = self.broken_since.lock().unwrap_or_else(PoisonError::into_inner);
        if since[side].take().is_some() && since.iter().all(Option::is_none) {
            self.to_window.say(Said::Trouble(None));
        }
    }

    /// For how long this side has not worked.
    fn does_not_work(&self, side: usize, why: &str) -> Duration {
        let mut since = self.broken_since.lock().unwrap_or_else(PoisonError::into_inner);
        let broken = since[side].get_or_insert_with(Instant::now).elapsed();
        if broken > PATIENCE {
            self.to_window.say(Said::Trouble(Some(why.to_owned())));
        }
        broken
    }
}
