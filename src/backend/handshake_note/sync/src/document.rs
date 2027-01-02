//! The small interface over the text CRDT, and Yrs behind it. Nothing outside this file names Yrs.
//!
//! Two rules that Yrs 0.26.0 needs:
//! - every window has an id of its own; two windows with one id end with different texts;
//! - who wrote what comes from the log and not from Yrs, whose `diff_range` panics as soon as a window typed exactly
//!   one character (`block_store.rs`, `find_pivot`).

use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use yrs::block::ClientID;
use yrs::types::Delta;
use yrs::updates::decoder::Decode;
use yrs::{GetString, Observable, ReadTxn, StateVector, Text, Transact, Update};

use crate::place::Piece;

/// At `pos`, the text `removed` made place for `inserted`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Splice {
    pub pos: usize,
    pub removed: String,
    pub inserted: String,
}

/// An update that cannot be taken: damaged, or made on changes that are not here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fault(pub String);

pub trait SharedText: Sized + Send {
    fn new(window: u64) -> Self;
    fn load(state: &[u8], window: u64) -> Result<Self, Fault>;
    /// Several own changes as one update, which others can take.
    fn change(&mut self, pieces: &[Piece]) -> Vec<u8>;
    /// Takes the update of another window, and says what it did to the text as bytes removed and text inserted.
    fn take(&mut self, update: &[u8]) -> Result<Vec<Piece>, Fault>;
    /// Whether the update holds only text of this window.
    fn is_only_of(update: &[u8], window: u64) -> Result<bool, Fault>;
    /// Everything, as one update.
    fn state(&self) -> Vec<u8>;
    fn text(&self) -> String;
}

pub struct Document {
    doc: yrs::Doc,
    text: yrs::TextRef,
    seen: Arc<Mutex<Vec<Piece>>>,
    _watch: yrs::Subscription,
}

const OWN: &str = "own";

impl SharedText for Document {
    fn new(window: u64) -> Self {
        let options = yrs::Options {
            client_id: ClientID::new(window),
            offset_kind: yrs::OffsetKind::Bytes,
            ..Default::default()
        };
        let doc = yrs::Doc::with_options(options);
        let text = doc.get_or_insert_text("note");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let into = seen.clone();
        let watch = text.observe(move |transaction, event| {
            // Own changes are known, and finding their place would walk through the whole text.
            if transaction.origin() == Some(&OWN.into()) {
                return;
            }
            let mut seen = into.lock().unwrap_or_else(PoisonError::into_inner);
            let mut at = 0;
            for delta in event.delta(transaction) {
                match delta {
                    Delta::Retain(length, _) => at += *length as usize,
                    Delta::Inserted(value, _) => {
                        let text = value.clone().to_string(transaction);
                        let length = text.len();
                        seen.push(Piece::Insert(at, text));
                        at += length;
                    }
                    Delta::Deleted(length) => seen.push(Piece::Delete(at, *length as usize)),
                }
            }
        });
        Document { doc, text, seen, _watch: watch }
    }

    fn load(state: &[u8], window: u64) -> Result<Self, Fault> {
        let mut document = Self::new(window);
        document.take(state)?;
        Ok(document)
    }

    fn change(&mut self, pieces: &[Piece]) -> Vec<u8> {
        let mut transaction = self.doc.transact_mut_with(OWN);
        for piece in pieces {
            match piece {
                Piece::Delete(at, length) => self.text.remove_range(&mut transaction, *at as u32, *length as u32),
                Piece::Insert(at, text) => self.text.insert(&mut transaction, *at as u32, text),
            }
        }
        transaction.encode_update_v1()
    }

    fn take(&mut self, update: &[u8]) -> Result<Vec<Piece>, Fault> {
        let update = decode(update)?;
        self.doc.transact_mut().apply_update(update).map_err(|error| Fault(error.to_string()))?;
        if self.doc.transact().has_missing_updates() {
            return Err(Fault("the change was made on changes that are not here".to_owned()));
        }
        Ok(std::mem::take(&mut *self.seen.lock().unwrap_or_else(PoisonError::into_inner)))
    }

    fn is_only_of(update: &[u8], window: u64) -> Result<bool, Fault> {
        // `state_vector()` leaves out windows whose text does not begin at their first character; this names them all.
        Ok(decode(update)?.state_vector_lower().iter().all(|(client, _)| client.get() == window))
    }

    fn state(&self) -> Vec<u8> {
        self.doc.transact().encode_state_as_update_v1(&StateVector::default())
    }

    fn text(&self) -> String {
        self.text.get_string(&self.doc.transact())
    }
}

fn decode(update: &[u8]) -> Result<Update, Fault> {
    Update::decode_v1(update).map_err(|error| Fault(error.to_string()))
}

/// A new id for a window. Yrs takes 53 bits.
pub fn fresh_window() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    (std::collections::hash_map::RandomState::new().build_hasher().finish() >> 12) | 1 << 40
}
