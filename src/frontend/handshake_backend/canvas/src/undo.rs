//! Taking a new card away again, and putting it back.

use handshake_app_state_canvas::{Board, Created, Frame};
use handshake_backend_loom::LoomBackend;
use reqwest::Method;

/// Returns the Atelier items the card named. Putting it back needs them, so a card that cannot be read stays.
pub async fn take_away(backend: &LoomBackend, board: &Board, placement: &str) -> Result<Vec<String>, String> {
    let before = crate::load(backend, board).await;
    let before = before.map_err(|error| format!("the card could not be read, so it was not removed: {error}"))?;
    let card = before.placements.into_iter().find(|card| card.placement_id == placement);
    let named = card.map(|card| card.atelier_refs).unwrap_or_default();
    let route = crate::card_route(placement);
    let Err(error) = backend.change(Method::DELETE, &board.workspace, &route, None).await else { return Ok(named) };
    // The answer may be lost while the card is gone.
    match crate::load(backend, board).await {
        Ok(now) if now.placements.iter().all(|card| card.placement_id != placement) => Ok(named),
        Ok(_) => Err(format!("{error}; the card is still on the canvas")),
        Err(again) => Err(format!("{error}; whether the card is gone could not be read: {again}")),
    }
}

/// Without a clear answer it counts as failed: nothing then says which card is the one of this undo step.
pub async fn put_back(
    backend: &LoomBackend,
    board: &Board,
    block: &str,
    frame: Frame,
    atelier: &[String],
) -> Result<Created, String> {
    crate::place(backend, board, block, frame, atelier).await
}
