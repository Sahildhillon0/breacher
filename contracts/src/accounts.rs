//! The [`Credentials`] contract and secret types.

use std::fmt;
use std::str::FromStr;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::{CredentialsError, ProviderId, SecretFingerprints, Timestamp};

/// Names an account: provider + label, written `provider:account` (e.g. `anthropic:work`).
/// Not a secret.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AccountRef {
    /// The provider.
    pub provider: ProviderId,
    /// The account label, unique per provider.
    pub account: String,
}

impl AccountRef {
    /// Builds a reference.
    pub fn new(provider: impl Into<ProviderId>, account: impl Into<String>) -> Self {
        Self { provider: provider.into(), account: account.into() }
    }
}

impl fmt::Display for AccountRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.provider, self.account)
    }
}

/// Error parsing an [`AccountRef`] from `provider:account`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("expected `provider:account`, got `{0}`")]
pub struct ParseAccountRefError(pub String);

impl FromStr for AccountRef {
    type Err = ParseAccountRefError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.split_once(':') {
            Some((p, a)) if !p.is_empty() && !a.is_empty() => Ok(Self::new(p, a)),
            _ => Err(ParseAccountRefError(s.to_owned())),
        }
    }
}

/// How an account authenticates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMethod {
    /// An API key.
    ApiKey,
    /// A cloud provider profile (Bedrock, Vertex AI, Azure / Foundry).
    Cloud,
    /// OAuth sign-in, only where the provider permits third-party apps.
    SignIn,
    /// A local server, no secret.
    Local,
    /// Read from an environment variable at startup; read-only.
    Env,
}

/// A secret string. Redacted in `Debug`, zeroised on drop, deliberately not serialisable.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// Wraps a secret.
    pub fn new(secret: impl Into<String>) -> Self {
        Self(secret.into())
    }

    /// The secret itself. Call only at the point of use (e.g. building a request header).
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// The last four characters, for display (`…abcd`). Empty for secrets shorter than 8.
    pub fn hint(&self) -> String {
        let n = self.0.chars().count();
        if n < 8 {
            return String::new();
        }
        self.0.chars().skip(n - 4).collect()
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// A usable credential, handed out by [`Credentials::get`]. Not serialisable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Credential {
    /// An API key.
    ApiKey(Secret),
    /// An OAuth access token.
    BearerToken {
        /// The token.
        token: Secret,
        /// Expiry, if known.
        expires_at: Option<Timestamp>,
        /// The refresh token that renews it, from the sign-in flow that issued it. Given to
        /// [`Credentials::add`]; [`Credentials::get`] never hands it out (`None` there), so only
        /// `accounts` ever holds it.
        refresh: Option<Secret>,
    },
    /// A reference to a cloud profile; Breacher never copies the cloud's credentials. This is what
    /// is stored; [`Credentials::get`] hands out a [`Credential::CloudSession`] for it instead.
    CloudProfile {
        /// The profile's name in the cloud's own tools (an AWS profile, a gcloud configuration,
        /// an Azure tenant).
        profile: String,
    },
    /// A cloud account's short-lived credentials, from the cloud's own tools for its profile
    /// (D-114): what [`Credentials::get`] hands out for a [`Credential::CloudProfile`]. Held in
    /// memory only: [`Credentials::add`] refuses it.
    CloudSession(CloudSession),
    /// A local server.
    Local {
        /// Base URL.
        base_url: String,
    },
}

impl Credential {
    /// The auth method this credential implies.
    pub fn method(&self) -> AuthMethod {
        match self {
            Self::ApiKey(_) => AuthMethod::ApiKey,
            Self::BearerToken { .. } => AuthMethod::SignIn,
            Self::CloudProfile { .. } | Self::CloudSession(_) => AuthMethod::Cloud,
            Self::Local { .. } => AuthMethod::Local,
        }
    }

    /// The non-secret display hint stored in [`AccountInfo::hint`].
    pub fn display_hint(&self) -> Option<String> {
        match self {
            Self::ApiKey(s) | Self::BearerToken { token: s, .. } => Some(s.hint()).filter(|h| !h.is_empty()),
            Self::CloudProfile { profile } => Some(profile.clone()),
            Self::CloudSession(_) => None,
            Self::Local { base_url } => Some(base_url.clone()),
        }
    }
}

/// Short-lived credentials from a cloud's own tools (D-114). Never stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudSession {
    /// AWS keys, for signing requests (SigV4): the profile's own, or temporary ones with a
    /// session token.
    Aws {
        /// The access key id.
        access_key_id: Secret,
        /// The secret access key.
        secret_access_key: Secret,
        /// The session token, for temporary keys.
        session_token: Option<Secret>,
        /// When they stop working, if known.
        expires_at: Option<Timestamp>,
    },
    /// An OAuth access token (Google Cloud, Microsoft Entra ID).
    Bearer {
        /// The token.
        token: Secret,
        /// When it stops working, if known.
        expires_at: Option<Timestamp>,
    },
}

impl CloudSession {
    /// When the credentials stop working, if known.
    pub fn expires_at(&self) -> Option<Timestamp> {
        match self {
            Self::Aws { expires_at, .. } | Self::Bearer { expires_at, .. } => *expires_at,
        }
    }
}

/// What [`Credentials::remove`] did about the account's token at the provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "revocation", rename_all = "snake_case")]
pub enum Revocation {
    /// Nothing Breacher issued: an API key the user made, a local server, a cloud profile. The
    /// key stays valid at the provider; the user manages it there.
    NotApplicable,
    /// The provider revoked the token.
    Revoked,
    /// The provider doesn't let Breacher revoke it: what the user should do instead.
    Unsupported {
        /// In words, e.g. where to revoke it by hand.
        what_to_do: String,
    },
    /// Revoking failed; the account was removed from Breacher anyway.
    Failed {
        /// Why, and what the user should do. Never contains the token.
        why: String,
    },
}

/// An account, as listed. Contains no secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountInfo {
    /// Which account.
    pub account: AccountRef,
    /// How it authenticates.
    pub method: AuthMethod,
    /// Whether it is the provider's default.
    pub is_default: bool,
    /// Non-secret display hint: last four characters of a key, profile name or base URL.
    pub hint: Option<String>,
}

/// Holds every account and hands out credentials.
///
/// Contract:
/// * [`Credentials::add`] on an existing account replaces its credential (key rotation);
/// * [`Credentials::get`] never hands out an expired token: it renews it first, or fails with
///   [`CredentialsError::Expired`] or [`CredentialsError::RefreshFailed`] naming the account;
///   it never answers with another account's credential instead; and it never hands out a
///   refresh token;
/// * [`Credentials::rename`] keeps the credential, method and default flag, under the new label;
/// * at most one default per provider; [`Credentials::set_default`] moves it;
/// * the first account added for a provider becomes its default;
/// * unknown accounts return [`CredentialsError::NotFound`];
/// * [`Credentials::validate`] checks presence, shape and expiry locally — a live check
///   against the provider belongs to the brain;
/// * secrets never appear in [`AccountInfo`] or in any `Debug` output.
#[async_trait]
pub trait Credentials: Send + Sync {
    /// Lists accounts, optionally for one provider.
    async fn list(&self, provider: Option<&ProviderId>) -> Result<Vec<AccountInfo>, CredentialsError>;

    /// Returns a usable credential, refreshing it first if needed. For a cloud account, its
    /// session from the cloud's own tools ([`Credential::CloudSession`]), never the profile
    /// reference; [`CredentialsError::RefreshFailed`] when none can be had.
    async fn get(&self, account: &AccountRef) -> Result<Credential, CredentialsError>;

    /// The provider's default account, if any.
    async fn default_account(&self, provider: &ProviderId) -> Result<Option<AccountRef>, CredentialsError>;

    /// Adds or replaces an account. A [`Credential::CloudSession`] is refused
    /// ([`CredentialsError::Invalid`]): it is short-lived and never stored.
    async fn add(&self, account: AccountRef, credential: Credential) -> Result<AccountInfo, CredentialsError>;

    /// Removes an account, revoking its sign-in token first where the provider allows it, and
    /// says what happened to the token. The account is removed even when revoking fails.
    async fn remove(&self, account: &AccountRef) -> Result<Revocation, CredentialsError>;

    /// Gives an account a new label within its provider. Refused for a label already taken
    /// ([`CredentialsError::Invalid`]).
    async fn rename(&self, account: &AccountRef, label: &str) -> Result<AccountInfo, CredentialsError>;

    /// Makes an account its provider's default.
    async fn set_default(&self, account: &AccountRef) -> Result<(), CredentialsError>;

    /// Local validity check.
    async fn validate(&self, account: &AccountRef) -> Result<(), CredentialsError>;

    /// Fingerprints of every secret held (keys and tokens of every account, environment ones
    /// included), for the scrubber to find them in text (#3). Never the secrets themselves.
    async fn fingerprints(&self) -> Result<SecretFingerprints, CredentialsError>;

    /// Runs an interactive sign-in flow. Unsupported unless the implementation and the
    /// provider's terms allow it.
    async fn sign_in(&self, account: AccountRef) -> Result<AccountInfo, CredentialsError> {
        Err(CredentialsError::Unsupported(format!("sign-in for `{account}`")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_ref_round_trips() {
        let r: AccountRef = "anthropic:work".parse().unwrap();
        assert_eq!(r, AccountRef::new("anthropic", "work"));
        assert_eq!(r.to_string(), "anthropic:work");
        assert!("anthropic".parse::<AccountRef>().is_err());
        assert!(":work".parse::<AccountRef>().is_err());
        assert!("anthropic:".parse::<AccountRef>().is_err());
    }

    #[test]
    fn secret_is_redacted() {
        let c = Credential::ApiKey(Secret::new("sk-very-secret-1234"));
        let shown = format!("{c:?}");
        assert!(!shown.contains("very-secret"), "{shown}");
        assert_eq!(c.display_hint().as_deref(), Some("1234"));
        assert_eq!(Secret::new("short").hint(), "");
    }

    #[test]
    fn hint_is_char_safe() {
        assert_eq!(Secret::new("ключ-доступа-éé12").hint(), "éé12");
    }
}
