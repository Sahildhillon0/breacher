//! Renewing and revoking sign-in tokens (D-089).
//!
//! A provider whose sign-in issues expiring tokens supplies a [`TokenIssuer`]; the harness hands
//! the ones it builds to [`KeychainCredentials`](crate::KeychainCredentials) in its config.
//! `get` renews a token before it expires, once for every caller waiting on it, and never falls
//! back to another account when renewing fails.

use std::time::Duration;

use async_trait::async_trait;
use thiserror::Error;

use breacher_contracts::{ProviderId, Secret, Timestamp};

/// A renewed token.
#[derive(Debug)]
pub struct Renewed {
    /// The new access token.
    pub token: Secret,
    /// When it expires, if the provider says.
    pub expires_at: Option<Timestamp>,
    /// A new refresh token, when the provider rotates them; `None` keeps the old one.
    pub refresh: Option<Secret>,
}

/// Why a token wasn't renewed. The words are for the user, and never contain a token.
#[derive(Debug, Error)]
pub enum RenewError {
    /// The provider is rate limiting and processed nothing: the same refresh token can be sent
    /// again after a wait. The issuer doesn't wait itself, since the accounts lock is held while
    /// it is asked.
    #[error("{why}")]
    RateLimited {
        /// How long the provider asked to wait, if it said.
        retry_after: Option<Duration>,
        /// What happened.
        why: String,
    },
    /// Anything else.
    #[error("{0}")]
    Failed(String),
}

impl From<String> for RenewError {
    fn from(why: String) -> Self {
        Self::Failed(why)
    }
}

/// How many times a rate-limited request is sent in all.
pub(crate) const RATE_LIMIT_TRIES: u32 = 3;
/// The first wait between tries when the provider doesn't say (doubling), and the longest.
const RETRY_WAIT: Duration = Duration::from_secs(2);
const MAX_RETRY_WAIT: Duration = Duration::from_secs(30);

/// How long to wait after `tries` rate-limited tries.
pub(crate) fn rate_limit_wait(tries: u32, retry_after: Option<Duration>) -> Duration {
    retry_after.unwrap_or(RETRY_WAIT * 2u32.pow(tries.saturating_sub(1))).min(MAX_RETRY_WAIT)
}

/// Which token a revocation is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    /// The access token the brain sends.
    Access,
    /// The long-lived refresh token; revoking it also ends the access tokens issued from it
    /// (RFC 7009), so it goes first.
    Refresh,
}

/// Renews and revokes one provider's sign-in tokens.
#[async_trait]
pub trait TokenIssuer: Send + Sync {
    /// The provider whose tokens these are.
    fn provider(&self) -> ProviderId;

    /// A new access token from a refresh token, asked for once: the caller tries again when rate
    /// limited.
    async fn renew(&self, refresh: &Secret) -> Result<Renewed, RenewError>;

    /// Revokes a token at the provider; `kind` says which one it is (RFC 7009's
    /// `token_type_hint`). `Err` says why, in words, never containing it.
    async fn revoke(&self, token: &Secret, kind: TokenKind) -> Result<(), String>;
}
