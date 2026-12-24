//! The account registry: the non-secret account list and settings, kept in keychain entries
//! (D-022), sharded so it fits Windows' Credential Manager (D-088).
//!
//! Format 2:
//! * `breacher/_registry`, the index: the providers with accounts, and the settings that belong to
//!   no account (`active_account`);
//! * `breacher/_registry/<provider>`, one shard per provider: its accounts in a compact form, each
//!   with its own settings (`model`), so a provider's shard grows with its own accounts only.
//!
//! Every entry must fit [`ENTRY_LIMIT`] UTF-16 code units, on every OS, so an account list that
//! works on Linux also works on Windows (whose Credential Manager stores 2,560 bytes of UTF-16).
//! Format 1 (Stage 3) was one entry holding every account and setting; it is read and rewritten
//! as format 2 on the first change, and never written again.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use breacher_contracts::{AccountInfo, AccountRef, AuthMethod, CredentialsError, ProviderId};

use super::storage;
use super::store::SecretStore;

/// The index entry. Its name is unchanged from format 1, so an old registry is found.
pub(crate) const INDEX: &str = "breacher/_registry";
/// The format this version writes.
pub(crate) const VERSION: u32 = 2;
/// The most UTF-16 code units one registry entry may hold: Windows Credential Manager's 2,560
/// bytes (`CRED_MAX_CREDENTIAL_BLOB_SIZE`), which `keyring` fills with UTF-16.
pub(crate) const ENTRY_LIMIT: usize = 1280;

/// The shard holding a provider's accounts.
pub(crate) fn shard_name(provider: &ProviderId) -> String {
    format!("{INDEX}/{provider}")
}

/// The index as stored.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Index {
    version: u32,
    /// Format 2: the providers that have a shard.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    providers: Vec<ProviderId>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    settings: BTreeMap<String, String>,
    /// Format 1 only: every account. Read for the migration, never written.
    #[serde(default, skip_serializing)]
    accounts: Vec<AccountInfo>,
}

/// A provider's shard as stored.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Shard {
    version: u32,
    accounts: Vec<Stored>,
}

/// One account, compactly: a shard holds a dozen or two in 1,280 characters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Stored {
    /// The label.
    #[serde(rename = "l")]
    pub(crate) label: String,
    #[serde(rename = "m")]
    pub(crate) method: AuthMethod,
    #[serde(rename = "d", default, skip_serializing_if = "is_false")]
    pub(crate) is_default: bool,
    /// Last four characters of a key, a profile name or a base URL.
    #[serde(rename = "h", default, skip_serializing_if = "Option::is_none")]
    pub(crate) hint: Option<String>,
    /// A sign-in token's expiry, in milliseconds since the epoch.
    #[serde(rename = "x", default, skip_serializing_if = "Option::is_none")]
    pub(crate) expires_at: Option<u64>,
    /// Whether a refresh token is kept in its own entry.
    #[serde(rename = "r", default, skip_serializing_if = "is_false")]
    pub(crate) refresh: bool,
    /// This account's settings (`model`).
    #[serde(rename = "s", default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) settings: BTreeMap<String, String>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl Stored {
    pub(crate) fn info(&self, provider: &ProviderId) -> AccountInfo {
        AccountInfo {
            account: AccountRef::new(provider.clone(), self.label.clone()),
            method: self.method,
            is_default: self.is_default,
            hint: self.hint.clone(),
        }
    }
}

/// The registry in memory.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Registry {
    /// Each provider's accounts, in the order they were added.
    pub(crate) providers: BTreeMap<ProviderId, Vec<Stored>>,
    /// Settings that belong to no account.
    pub(crate) settings: BTreeMap<String, String>,
    /// What was read, entry by entry, so only changed entries are written.
    read: BTreeMap<String, String>,
}

impl Registry {
    /// Every account, as listed.
    pub(crate) fn infos(&self) -> Vec<AccountInfo> {
        self.providers.iter().flat_map(|(provider, accounts)| accounts.iter().map(|a| a.info(provider))).collect()
    }

    pub(crate) fn find(&self, account: &AccountRef) -> Option<&Stored> {
        self.providers.get(&account.provider)?.iter().find(|a| a.label == account.account)
    }

    pub(crate) fn find_mut(&mut self, account: &AccountRef) -> Option<&mut Stored> {
        self.providers.get_mut(&account.provider)?.iter_mut().find(|a| a.label == account.account)
    }

    /// The account a setting name belongs to: `model.local:default` is `local:default`'s
    /// `model`, when that account exists.
    fn owner(&self, key: &str) -> Option<(AccountRef, String)> {
        let (name, account) = key.split_once('.')?;
        let account: AccountRef = account.parse().ok()?;
        self.find(&account).map(|_| (account, name.to_string()))
    }

    pub(crate) fn setting(&self, key: &str) -> Option<String> {
        match self.owner(key) {
            Some((account, name)) => self.find(&account)?.settings.get(&name).cloned(),
            None => self.settings.get(key).cloned(),
        }
    }

    pub(crate) fn set_setting(&mut self, key: &str, value: Option<String>) {
        let slot = match self.owner(key) {
            Some((account, name)) => match self.find_mut(&account) {
                Some(stored) => (&mut stored.settings, name),
                None => return,
            },
            None => (&mut self.settings, key.to_string()),
        };
        let (settings, name) = slot;
        match value {
            Some(value) => settings.insert(name, value),
            None => settings.remove(&name),
        };
    }

    /// Reads the registry: format 2 as it is, format 1 converted (written as format 2 on the
    /// next save), nothing as empty.
    pub(crate) fn load(store: &dyn SecretStore) -> Result<Self, CredentialsError> {
        let Some(json) = store.get(INDEX).map_err(storage)? else { return Ok(Self::default()) };
        let index: Index = serde_json::from_str(&json).map_err(|_| unreadable(INDEX))?;
        let mut registry = Self::default();
        match index.version {
            1 => {
                registry.settings = index.settings;
                for info in index.accounts {
                    let stored = Stored {
                        label: info.account.account,
                        method: info.method,
                        is_default: info.is_default,
                        hint: info.hint,
                        expires_at: None,
                        refresh: false,
                        settings: BTreeMap::new(),
                    };
                    registry.providers.entry(info.account.provider).or_default().push(stored);
                }
                // Format 1 kept `model.<account>` with the other settings: it moves to its account.
                for key in registry.settings.keys().cloned().collect::<Vec<_>>() {
                    if let Some((account, name)) = registry.owner(&key) {
                        let value = registry.settings.remove(&key);
                        if let (Some(stored), Some(value)) = (registry.find_mut(&account), value) {
                            stored.settings.insert(name, value);
                        }
                    }
                }
                // Nothing of format 1 matches what format 2 would write, so the first save
                // writes every shard and then the index.
            }
            VERSION => {
                registry.settings = index.settings;
                registry.read.insert(INDEX.to_string(), json);
                for provider in index.providers {
                    let name = shard_name(&provider);
                    let json = store.get(&name).map_err(storage)?.ok_or_else(|| {
                        CredentialsError::Storage(format!(
                            "the account list of {provider} ({name}) is missing from the keychain"
                        ))
                    })?;
                    let shard: Shard = serde_json::from_str(&json).map_err(|_| unreadable(&name))?;
                    if shard.version != VERSION {
                        return Err(unreadable(&name));
                    }
                    registry.read.insert(name, json);
                    registry.providers.insert(provider, shard.accounts);
                }
            }
            newer if newer > VERSION => {
                return Err(CredentialsError::Storage(format!(
                    "the account registry was written by a newer Breacher (format {newer})"
                )));
            }
            _ => return Err(unreadable(INDEX)),
        }
        Ok(registry)
    }

    /// Whether [`Self::save`] would take this registry. Asked before a secret is stored for it:
    /// a refused account must leave nothing behind.
    pub(crate) fn check(&self) -> Result<(), CredentialsError> {
        self.entries().map(|_| ())
    }

    /// The shards and the index as they are stored, each checked against [`ENTRY_LIMIT`].
    fn entries(&self) -> Result<(Vec<(String, String)>, String), CredentialsError> {
        let mut writes: Vec<(String, String)> = Vec::new();
        let mut providers = Vec::new();
        for (provider, accounts) in self.providers.iter().filter(|(_, accounts)| !accounts.is_empty()) {
            let json = encode(&Shard { version: VERSION, accounts: accounts.clone() })?;
            let name = shard_name(provider);
            if units(&json) > ENTRY_LIMIT {
                return Err(CredentialsError::Invalid(format!(
                    "{provider} has too many accounts to keep: its account list must fit one keychain entry \
                     ({ENTRY_LIMIT} characters, what Windows' Credential Manager holds). Remove one of its \
                     accounts first, or shorten their labels."
                )));
            }
            providers.push(provider.clone());
            writes.push((name, json));
        }
        let index =
            encode(&Index { version: VERSION, providers, settings: self.settings.clone(), accounts: Vec::new() })?;
        if units(&index) > ENTRY_LIMIT {
            return Err(CredentialsError::Invalid(format!(
                "the settings kept with the accounts must fit one keychain entry ({ENTRY_LIMIT} characters)"
            )));
        }
        Ok((writes, index))
    }

    /// Writes what changed: the shards first, then the index, then removes shards no provider
    /// uses any more. Every entry is checked before anything is written, so an account list too
    /// long for one entry changes nothing.
    pub(crate) fn save(&self, store: &dyn SecretStore) -> Result<(), CredentialsError> {
        let (writes, index) = self.entries()?;
        for (name, json) in &writes {
            if self.read.get(name) != Some(json) {
                store.set(name, json).map_err(storage)?;
            }
        }
        if self.read.get(INDEX) != Some(&index) {
            store.set(INDEX, &index).map_err(storage)?;
        }
        // Shards that were read but are no longer written: their provider has no account left.
        for name in self.read.keys().filter(|name| name.as_str() != INDEX) {
            if !writes.iter().any(|(written, _)| written == name) {
                store.delete(name).map_err(storage)?;
            }
        }
        Ok(())
    }
}

/// UTF-16 code units, which is what Windows stores.
pub(crate) fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

fn encode<T: Serialize>(value: &T) -> Result<String, CredentialsError> {
    serde_json::to_string(value).map_err(|_| CredentialsError::Storage("could not encode the account registry".into()))
}

fn unreadable(name: &str) -> CredentialsError {
    CredentialsError::Storage(format!("the account registry ({name}) is unreadable"))
}
