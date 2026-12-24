//! Sign-in methods: flows that turn a browser sign-in into a stored credential (ARCHITECTURE §6).
//! Each is a concrete type the harness drives; none opens a browser or draws anything.
//!
//! OpenRouter's OAuth PKCE flow is a loopback sign-in; Anthropic's is the code-paste flow
//! Claude Code uses, for a Claude subscription or an Anthropic Console API key (D-136).

pub mod anthropic;
mod loopback;
pub mod openrouter;
mod pkce;

/// Why a sign-in didn't produce a credential. Never contains a code, verifier or key.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SignInError {
    /// The local callback listener couldn't start.
    #[error("couldn't start the sign-in listener: {0}")]
    Listener(String),
    /// Something in this process failed before the provider was reached (the random generator,
    /// say).
    #[error("sign-in couldn't run: {0}")]
    Local(String),
    /// Nobody came back from the browser in time.
    #[error("sign-in timed out; start it again")]
    TimedOut,
    /// The user (or the provider) said no.
    #[error("sign-in didn't finish: {0}")]
    Denied(String),
    /// The provider couldn't be reached.
    #[error("couldn't reach the provider: {0}")]
    Network(String),
    /// The provider refused to turn the code into a key.
    #[error("the provider didn't issue a key: {0}")]
    Exchange(String),
}
