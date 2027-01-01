//! The connection to the person's own backend: one client with fixed limits, and the sign-in key on a request.

pub mod authorized;
pub mod http;

pub use authorized::{origin, send_error_detail, AuthenticatedRequest, AuthenticatedRequestError, Authorize};
pub use http::{build_client, shared_client};
