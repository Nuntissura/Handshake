use std::collections::{BTreeMap, BTreeSet};

/// A code document in an open tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Document {
    /// Stays the same while the tab is open.
    pub id: String,
    pub language: String,
    /// Empty when it has no file yet; the servers do not get such a text.
    pub file: String,
    /// Another number for each change of the text.
    pub version: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Effect {
    /// Look on this computer for what serves the language; the answer is [`Servers::found`].
    Find(String),
    /// Nothing uses the language any more.
    End(String),
    /// Give the whole text as it is now.
    Send(Document),
    Close { id: String, language: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Found {
    Looking,
    Nothing,
    Served,
}

/// Which languages are served and what the servers know of the documents. It only decides; the host does it.
#[derive(Debug, Default)]
pub(crate) struct Servers {
    languages: BTreeMap<String, Found>,
    sent: BTreeMap<String, Document>,
    seen: Vec<Document>,
    changed: bool,
}

impl Servers {
    pub(crate) fn update(&mut self, documents: &[Document]) -> Vec<Effect> {
        if !std::mem::take(&mut self.changed) && self.seen == documents {
            return Vec::new();
        }
        self.seen = documents.to_vec();
        let mut effects = Vec::new();
        let used: BTreeSet<&str> = documents.iter().map(|document| document.language.as_str()).collect();
        self.sent.retain(|id, sent| {
            let same = |document: &&Document| document.id == *id;
            let now = documents.iter().find(same);
            let stays = now.is_some_and(|now| now.language == sent.language && now.file == sent.file);
            if !stays && used.contains(sent.language.as_str()) {
                effects.push(Effect::Close { id: id.clone(), language: sent.language.clone() });
            }
            stays
        });
        self.languages.retain(|language, found| {
            let stays = used.contains(language.as_str());
            if !stays && *found == Found::Served {
                effects.push(Effect::End(language.clone()));
            }
            stays
        });
        for language in used {
            if !self.languages.contains_key(language) {
                self.languages.insert(language.to_owned(), Found::Looking);
                effects.push(Effect::Find(language.to_owned()));
            }
        }
        for document in documents {
            let served = self.languages.get(&document.language) == Some(&Found::Served);
            let known = self.sent.get(&document.id).is_some_and(|sent| sent.version == document.version);
            if served && !known && !document.file.trim().is_empty() {
                self.sent.insert(document.id.clone(), document.clone());
                effects.push(Effect::Send(document.clone()));
            }
        }
        effects
    }

    /// False when the answer is no longer wanted.
    pub(crate) fn found(&mut self, language: &str, served: bool) -> bool {
        match self.languages.get_mut(language) {
            Some(found @ Found::Looking) => {
                *found = if served { Found::Served } else { Found::Nothing };
                self.changed = true;
                true
            }
            _ => false,
        }
    }

    /// Programs were added or removed: look again for these languages and give their documents anew.
    pub(crate) fn look_again(&mut self, languages: impl Fn(&str) -> bool) {
        self.languages.retain(|language, _| !languages(language));
        self.sent.retain(|_, sent| !languages(&sent.language));
        self.changed = true;
    }

    pub(crate) fn sent(&self, id: &str) -> Option<&Document> {
        self.sent.get(id)
    }
}
