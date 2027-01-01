//! The HTTP client for the person's own backend. It never follows a redirect: the sign-in key would go along.

use std::sync::OnceLock;
use std::time::Duration;

/// A backend that accepts the connection but never completes it may not hold a worker for the system's default.
pub const CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);
/// The outer limit of a request; a call may set a shorter or longer one of its own.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

pub fn build_client(request_timeout: Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(request_timeout)
        .build()
        .expect("the bounded backend client must be constructible")
}

/// The one connection pool of the app.
pub fn shared_client() -> reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| build_client(REQUEST_TIMEOUT)).clone()
}
