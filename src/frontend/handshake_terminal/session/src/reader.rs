use std::time::{Duration, Instant};

use base64::Engine as _;
use reqwest::{Method, Url};
use serde_json::Value;

use crate::link::Backend;
use crate::{Changed, Shared};

/// Bytes read into the screen while it is held, so that drawing never waits long.
const SLICE: usize = 16 * 1024;
/// How long the backend may hold a question for new output. Shorter than the limit of a request.
const WAIT_MS: u64 = 5_000;
/// While a program has not finished its picture; it is shown after this time anyway.
const SHORT_WAIT_MS: u64 = 150;
const AGAIN_AFTER: [Duration; 3] = [Duration::from_millis(500), Duration::from_secs(1), Duration::from_secs(5)];

/// Reads output until the shell has ended or the terminal is gone.
///
/// `answer` gets each answer before its output is shown. `reply` gets what the terminal itself answers to programs.
pub(crate) async fn read(
    backend: Backend,
    output: Url,
    shared: Shared,
    changed: Changed,
    mut answer: impl FnMut(&Value) + Send,
    reply: impl Fn(String) + Send,
) {
    let mut next = 0u64;
    let mut faults = 0;
    loop {
        let wait = if shared.lock().screen.unfinished() { SHORT_WAIT_MS } else { WAIT_MS };
        let mut url = output.clone();
        url.query_pairs_mut().append_pair("since", &next.to_string()).append_pair("wait_ms", &wait.to_string());
        let body = match backend.send(Method::GET, url, None).await {
            Ok(body) => body.unwrap_or(Value::Null),
            Err(failure) => {
                shared.lock().problem = Some(failure.text);
                changed();
                if failure.refused {
                    return;
                }
                tokio::time::sleep(AGAIN_AFTER[faults.min(AGAIN_AFTER.len() - 1)]).await;
                faults += 1;
                continue;
            }
        };
        let recovered = std::mem::take(&mut faults) > 0;
        answer(&body);
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(body["data"].as_str().unwrap_or_default())
            .unwrap_or_default();
        next = body["next"].as_u64().unwrap_or(next);
        if body["skipped"].as_bool() == Some(true) {
            let mut state = shared.lock();
            state.skipped = true;
            state.screen.skip();
        }
        for slice in bytes.chunks(SLICE) {
            let replies = {
                let mut state = shared.lock();
                state.screen.feed(slice);
                state.screen.take_replies()
            };
            if !replies.is_empty() {
                reply(replies);
            }
            tokio::task::yield_now().await;
        }
        let exit_code = body["exit_code"].as_i64();
        let busy = body["busy"].as_bool().unwrap_or(false);
        let show = {
            let mut state = shared.lock();
            let unfinished = state.screen.unfinished();
            state.screen.settle(Instant::now());
            let show = recovered || !bytes.is_empty() || unfinished || busy != state.busy || exit_code.is_some();
            state.busy = busy;
            state.exit_code = exit_code;
            if recovered {
                state.problem = None;
            }
            show
        };
        if show {
            changed();
        }
        if exit_code.is_some() {
            return;
        }
    }
}
