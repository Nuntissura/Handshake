//! The signed-in person, without a screen toolkit and without a network library.
//!
//! * [`context`]: who is signed in, and the keys, given out only for the backend that issued them.
//! * [`lifetime`]: how long the server lets this sign-in last.
//! * [`sign_in`]: the steps of signing in and out, as a host drives them. Calls to the backend leave as data.

pub mod context;
pub mod lifetime;
pub mod sign_in;

pub use context::AuthenticatedContext;
pub use lifetime::{SignInLifetime, SignInSettings, SignInStatus, DEFAULT_SIGN_IN_MINUTES};
pub use sign_in::{Action, SignIn};
