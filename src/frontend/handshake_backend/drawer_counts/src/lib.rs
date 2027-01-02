//! Reads the numbers on the cards of the bottom drawer.

use handshake_app_state_drawer_counts::{Answer, Ask, Card, Count};
use handshake_backend_loom::{part, LoomBackend};
use reqwest::Method;

/// `today` is the date of the journal page, as 2027-01-31.
pub async fn ask(backend: &LoomBackend, ask: Ask, today: &str) -> Answer {
    let result = match ask.card {
        Card::Agenda => agenda(backend, &ask.workspace, today).await,
        Card::Lists => blocks(backend, &ask.workspace, "view_def").await,
        Card::Notes => blocks(backend, &ask.workspace, "note").await,
    };
    Answer { turn: ask.turn, card: ask.card, result }
}

/// The backend makes the page when it does not exist yet.
async fn agenda(backend: &LoomBackend, workspace: &str, today: &str) -> Result<Count, String> {
    let page = backend.send_json(Method::PUT, workspace, &format!("journals/{}", part(today)), None).await?;
    let title = page["title"].as_str().filter(|title| !title.trim().is_empty());
    Ok(Count { number: usize::from(title.is_some()), line: title.unwrap_or("No agenda today").to_owned() })
}

async fn blocks(backend: &LoomBackend, workspace: &str, kind: &str) -> Result<Count, String> {
    let view = backend.get(workspace, "views/all", &[("content_type", kind)]).await?;
    let number = view["blocks"].as_array().map_or(0, Vec::len);
    Ok(Count { number, line: if number == 1 { "1 item".to_owned() } else { format!("{number} items") } })
}
