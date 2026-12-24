//! `breacher-accounts` — holds every account and API key, in the OS keychain.
//!
//! [`KeychainCredentials`] keeps any number of accounts per provider in the OS keychain (or, when
//! there is none and the user agrees, an encrypted file), exposes environment-variable keys as
//! read-only accounts, and renews and revokes sign-in tokens through each provider's
//! [`TokenIssuer`], and gets cloud accounts' short-lived credentials from the cloud's own tools
//! ([`cloud::CloudSource`]), never storing them.

pub mod cloud;
mod fingerprint;
mod issuer;
mod keychain;
pub mod memory;
pub mod methods;

pub use issuer::{RenewError, Renewed, TokenIssuer, TokenKind};
pub use keychain::{
    ENV_ACCOUNT, EnvKey, Imported, KeychainConfig, KeychainCredentials, SecretsListener, StorageStatus,
};
