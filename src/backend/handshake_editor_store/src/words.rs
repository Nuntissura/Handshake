//! The words that a person added to the spelling check.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use surrealdb_types::{Datetime, SurrealValue};
use unicode_normalization::UnicodeNormalization;

use crate::{bind, invalid, Binds, Host, Store};

const MOST_WORDS: i64 = 20_000;
const LONGEST: usize = 100;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Word {
    word: String,
}

#[derive(Serialize, SurrealValue)]
#[surreal(crate = "surrealdb_types")]
struct Kept {
    word: String,
    added: Datetime,
}

impl Word {
    /// The same word is always the same bytes: composed letters, and no spaces around it.
    fn binds(self) -> Result<Binds, Response> {
        let word: String = self.word.trim().nfc().collect();
        if word.is_empty() || word.chars().count() > LONGEST || word.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(invalid("This is not one word."));
        }
        Ok(vec![bind("word", word), bind("most", MOST_WORDS)])
    }
}

pub(crate) fn routes<H: Host>() -> Router<Store<H>> {
    Router::new()
        .route("/account/own-words", get(list::<H>))
        .route("/account/own-words/add", post(add::<H>))
        .route("/account/own-words/remove", post(remove::<H>))
}

async fn list<H: Host>(State(store): State<Store<H>>, headers: HeaderMap) -> Result<Json<Value>, Response> {
    let person = store.host.person(&headers, false).await?;
    let statement = "SELECT word, added FROM editor_own_words WHERE owner = $auth.account_id ORDER BY word;";
    let words: Vec<Kept> = store.host.rows(&person, statement.to_owned(), Vec::new()).await?;
    Ok(Json(json!({ "words": words })))
}

/// A word that is there already stays as it is.
async fn add<H: Host>(
    State(store): State<Store<H>>,
    headers: HeaderMap,
    Json(word): Json<Word>,
) -> Result<StatusCode, Response> {
    let person = store.host.person(&headers, true).await?;
    let binds = word.binds()?;
    let _changing = store.change(&person).await;
    let statement = "{
        LET $row = type::record('editor_own_words', [$auth.account_id, $word]);
        LET $full = !record::exists($row)
            AND array::len((SELECT VALUE id FROM editor_own_words WHERE owner = $auth.account_id)) >= $most;
        IF !$full AND !record::exists($row) {
            IF array::len((CREATE $row SET owner = $auth.account_id, word = $word RETURN VALUE word)) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; };
        };
        RETURN [$full];
    };";
    let full: Vec<bool> = store.host.rows(&person, statement.to_owned(), binds).await?;
    if full.first() == Some(&true) {
        return Err(invalid("There are too many words of your own. Remove some first."));
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn remove<H: Host>(
    State(store): State<Store<H>>,
    headers: HeaderMap,
    Json(word): Json<Word>,
) -> Result<StatusCode, Response> {
    let person = store.host.person(&headers, true).await?;
    let binds = word.binds()?;
    let statement = "{
        DELETE type::record('editor_own_words', [$auth.account_id, $word]) RETURN NONE;
        RETURN [true];
    };";
    store.host.rows::<bool>(&person, statement.to_owned(), binds).await?;
    Ok(StatusCode::NO_CONTENT)
}
