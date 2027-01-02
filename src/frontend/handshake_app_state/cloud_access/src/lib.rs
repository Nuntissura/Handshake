//! The access to cloud models: the API keys, and logging in with the program of the provider itself. A key and the
//! answer to a prompt leave their field as soon as they are sent, and no text or log line here holds them.

pub mod login;
pub mod providers;

pub use login::Login;
pub use providers::Providers;

/// Who an API key can be for. Gemini is not offered.
pub const KEY_PROVIDERS: [(&str, &str); 2] = [("anthropic", "Anthropic (Claude)"), ("openai", "OpenAI (GPT)")];

/// Who has an own program to log in with, and the one command that may start it.
pub const LOGIN_PROVIDERS: [(&str, &str, &[&str]); 2] =
    [("claude_code", "claude", &["auth", "login"]), ("codex", "codex", &["login"])];

pub fn takes_key(provider: &str) -> bool {
    KEY_PROVIDERS.iter().any(|(id, _)| *id == provider)
}

pub fn takes_login(provider: &str) -> bool {
    LOGIN_PROVIDERS.iter().any(|(id, _, _)| *id == provider)
}

/// The two parts of the page that the settings show.
#[derive(Default)]
pub struct CloudAccess {
    pub providers: Providers,
    pub login: Login,
}

impl CloudAccess {
    /// Forgets what a person typed but did not send.
    pub fn clear_typed(&mut self) {
        self.providers.clear_keys();
        self.login.clear_typed();
    }

    /// The same page for a picture of the window, without anything that was typed.
    pub fn without_secrets(&self) -> Self {
        Self { providers: self.providers.without_keys(), login: self.login.without_typed() }
    }
}
