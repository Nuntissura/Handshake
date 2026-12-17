//! The host's rule for AccessKit author ids (AC215-7).
//!
//! An author id is the address a model steers by, so it is never renamed or rewritten. Existing ids mix
//! dots, hyphens, underscores, `#instance` suffixes and content-derived parts; the grammar therefore only
//! refuses what the host's click and set-value tokens already refuse (`mcp/action.rs`
//! `valid_click_token_field`).

use std::collections::HashMap;

/// The same byte budget the host's action receipts have for a target id.
pub const MAX_AUTHOR_ID_BYTES: usize = 256;

/// The same node limit one window's accessibility frame has.
pub const MAX_COMPOSED_IDS: usize = 100_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthorIdError {
    Empty,
    TooLong {
        bytes: usize,
    },
    ControlCharacter {
        author_id: String,
    },
    Duplicate {
        author_id: String,
    },
    /// Two different ids hash to one node key.
    NodeKeyCollision {
        author_id: String,
        earlier: String,
    },
    TooMany,
}

impl std::fmt::Display for AuthorIdError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "author id is empty"),
            Self::TooLong { bytes } => write!(
                f,
                "author id has {bytes} bytes, over the limit of {MAX_AUTHOR_ID_BYTES}"
            ),
            Self::ControlCharacter { author_id } => {
                write!(f, "author id {author_id:?} contains a control character")
            }
            Self::Duplicate { author_id } => {
                write!(f, "author id {author_id:?} is used by two nodes")
            }
            Self::NodeKeyCollision { author_id, earlier } => write!(
                f,
                "author ids {author_id:?} and {earlier:?} have the same node key"
            ),
            Self::TooMany => write!(f, "composed tree has more than {MAX_COMPOSED_IDS} ids"),
        }
    }
}

impl std::error::Error for AuthorIdError {}

pub fn validate(author_id: &str) -> Result<(), AuthorIdError> {
    if author_id.is_empty() {
        return Err(AuthorIdError::Empty);
    }
    if author_id.len() > MAX_AUTHOR_ID_BYTES {
        return Err(AuthorIdError::TooLong {
            bytes: author_id.len(),
        });
    }
    if author_id.chars().any(char::is_control) {
        return Err(AuthorIdError::ControlCharacter {
            author_id: author_id.to_owned(),
        });
    }
    Ok(())
}

/// The model-facing id is the author id itself. Any flattening would make existing ids meet, for example
/// `command-palette.search` and `command-palette-search`.
pub fn stable_id(author_id: &str) -> &str {
    author_id
}

/// The key of the node that carries `author_id`: FNV-1a 64 over its UTF-8 bytes. It depends on the id alone,
/// so a node keeps its key across frames, restarts and moves between windows.
pub fn node_key(author_id: &str) -> u64 {
    author_id
        .bytes()
        .fold(0xCBF2_9CE4_8422_2325, |hash: u64, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01B3)
        })
}

/// The ids of one composed tree: every window, pane and popup that a model sees as one surface.
#[derive(Debug, Default)]
pub struct ComposedIds<'a> {
    by_key: HashMap<u64, &'a str>,
}

impl<'a> ComposedIds<'a> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds one node's id and returns its key. A refused id is not added.
    pub fn insert(&mut self, author_id: &'a str) -> Result<u64, AuthorIdError> {
        validate(author_id)?;
        self.insert_keyed(author_id, node_key(author_id))
    }

    fn insert_keyed(&mut self, author_id: &'a str, key: u64) -> Result<u64, AuthorIdError> {
        if let Some(&earlier) = self.by_key.get(&key) {
            return Err(if earlier == author_id {
                AuthorIdError::Duplicate {
                    author_id: author_id.to_owned(),
                }
            } else {
                AuthorIdError::NodeKeyCollision {
                    author_id: author_id.to_owned(),
                    earlier: earlier.to_owned(),
                }
            });
        }
        if self.by_key.len() >= MAX_COMPOSED_IDS {
            return Err(AuthorIdError::TooMany);
        }
        self.by_key.insert(key, author_id);
        Ok(key)
    }

    pub fn author_id(&self, key: u64) -> Option<&'a str> {
        self.by_key.get(&key).copied()
    }

    pub fn len(&self) -> usize {
        self.by_key.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_key.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grammar_refuses_only_empty_long_and_control() {
        for id in [
            "tab",
            "code_editor_cursor_3#2",
            "shell.chrome.theme-toggle",
            "locus-ref-chip-wp-a%2D%2Dpath%2Db--path-1.2",
            "handpick.result.files:src/Mijn map/één.md",
        ] {
            assert_eq!(validate(id), Ok(()), "{id}");
        }
        let longest = "a".repeat(MAX_AUTHOR_ID_BYTES);
        assert_eq!(validate(&longest), Ok(()));
        assert_eq!(
            validate(&format!("{longest}a")),
            Err(AuthorIdError::TooLong {
                bytes: MAX_AUTHOR_ID_BYTES + 1
            })
        );
        assert_eq!(validate(""), Err(AuthorIdError::Empty));
        for id in ["a\nb", "a\u{0}", "\u{85}a"] {
            assert!(matches!(
                validate(id),
                Err(AuthorIdError::ControlCharacter { .. })
            ));
        }
    }

    #[test]
    fn node_keys_match_the_published_fnv1a_64_vectors() {
        assert_eq!(node_key(""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(node_key("a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(node_key("foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn one_id_on_two_nodes_is_refused_and_the_first_stays() {
        let mut ids = ComposedIds::new();
        let key = ids.insert("pane.close").unwrap();
        assert_eq!(
            ids.insert("pane.close"),
            Err(AuthorIdError::Duplicate {
                author_id: "pane.close".into()
            })
        );
        assert_eq!(ids.insert(""), Err(AuthorIdError::Empty));
        assert_eq!((ids.len(), ids.author_id(key)), (1, Some("pane.close")));
    }

    #[test]
    fn different_ids_with_one_key_are_named_as_a_collision() {
        let mut ids = ComposedIds::new();
        ids.insert_keyed("first", 7).unwrap();
        assert_eq!(
            ids.insert_keyed("second", 7),
            Err(AuthorIdError::NodeKeyCollision {
                author_id: "second".into(),
                earlier: "first".into()
            })
        );
    }

    #[test]
    fn composed_tree_has_a_typed_limit() {
        let names: Vec<String> = (0..=MAX_COMPOSED_IDS).map(|n| format!("row-{n}")).collect();
        let mut ids = ComposedIds::new();
        for name in &names[..MAX_COMPOSED_IDS] {
            ids.insert(name).unwrap();
        }
        assert_eq!(
            ids.insert(&names[MAX_COMPOSED_IDS]),
            Err(AuthorIdError::TooMany)
        );
        assert_eq!(ids.len(), MAX_COMPOSED_IDS);
    }
}
