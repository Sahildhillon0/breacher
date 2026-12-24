//! The seam between [`KeychainCredentials`](super::KeychainCredentials) and where secrets
//! actually live: the OS keychain in production, memory in tests (tests never touch the real
//! keychain — AGENT.md rule 10).

use std::collections::HashMap;
use std::sync::Mutex;

/// The keychain service every Breacher entry is filed under is its full name, e.g.
/// `breacher/anthropic/default`; this is the constant user field.
const USER: &str = "breacher";

/// Why a store operation failed. Never carries a secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoreError(pub(crate) String, pub(crate) Reach);

impl StoreError {
    /// A failure that says nothing about whether the keychain is there.
    pub(crate) fn other(why: impl Into<String>) -> Self {
        Self(why.into(), Reach::Other)
    }
}

/// What a keychain failure says about the keychain (D-090).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reach {
    /// There is no keychain service to use: the encrypted file may be offered.
    Missing,
    /// The keychain is there but locked, or refused access: the user unlocks or allows it.
    Refused,
    /// Anything else.
    Other,
}

/// A flat map of entry names to secret strings.
pub(crate) trait SecretStore: Send + Sync {
    /// The value of an entry, or `None` if there is no such entry.
    fn get(&self, name: &str) -> Result<Option<String>, StoreError>;
    /// Creates or replaces an entry.
    fn set(&self, name: &str, value: &str) -> Result<(), StoreError>;
    /// Deletes an entry; deleting a missing entry is not an error.
    fn delete(&self, name: &str) -> Result<(), StoreError>;
}

/// The OS keychain via the `keyring` crate: Secret Service on Linux, Keychain on macOS,
/// Credential Manager on Windows.
pub(crate) struct OsKeychain;

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
impl OsKeychain {
    fn entry(name: &str) -> Result<keyring::Entry, StoreError> {
        keyring::Entry::new(name, USER).map_err(describe)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
impl SecretStore for OsKeychain {
    fn get(&self, name: &str) -> Result<Option<String>, StoreError> {
        match Self::entry(name)?.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(err) => Err(describe(err)),
        }
    }

    fn set(&self, name: &str, value: &str) -> Result<(), StoreError> {
        let entry = Self::entry(name)?;
        write_verified(
            || entry.set_password(value).map_err(describe),
            || match entry.get_password() {
                Ok(value) => Ok(Some(value)),
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(err) => Err(describe(err)),
            },
            value,
        )
    }

    fn delete(&self, name: &str) -> Result<(), StoreError> {
        match Self::entry(name)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(err) => Err(describe(err)),
        }
    }
}

/// How many times a write is tried before it is given up on.
const WRITE_ATTEMPTS: u32 = 8;

/// Writes with `write` until `read` gives back exactly `value` (D-113). The OS keychain doesn't
/// always keep what it is given: on 2026-12-03, gnome-keyring through `keyring` 3.6.3 (its
/// `secret-service` 4.0 backend, `crypto-rust`) stored an empty value for about one write in
/// three, new entries and updates alike, whatever the value, and kept it empty. A write that
/// never holds is an error, never a silent loss.
pub(crate) fn write_verified(
    mut write: impl FnMut() -> Result<(), StoreError>,
    mut read: impl FnMut() -> Result<Option<String>, StoreError>,
    value: &str,
) -> Result<(), StoreError> {
    for _ in 0..WRITE_ATTEMPTS {
        write()?;
        if read()?.as_deref() == Some(value) {
            return Ok(());
        }
    }
    Err(StoreError::other(format!(
        "the OS keychain didn't keep what was written to it ({WRITE_ATTEMPTS} tries); try again, and if it goes \
         on, the keychain service needs a look"
    )))
}

/// Words for a keychain error, and what it says about the keychain. Built by hand, because some
/// variants carry the raw bytes of an entry (which could be a secret).
///
/// `keyring` folds each OS's errors into two kinds, differently per OS:
/// * Linux (Secret Service): `NoStorageAccess` is a locked collection, a dismissed unlock prompt
///   or no result; `PlatformFailure` is everything else, chiefly no D-Bus session or no service.
/// * macOS: `NoStorageAccess` is no keychain (`errSecNoSuchKeychain`, `errSecNotAvailable`,
///   `errSecInvalidKeychain`, `errSecReadOnly`); a denied or cancelled access is `PlatformFailure`.
/// * Windows: `NoStorageAccess` is no logon session to keep credentials in; the rest is
///   `PlatformFailure`.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn describe(err: keyring::Error) -> StoreError {
    // Which kind means what, on this OS.
    let (no_access, failure) =
        if cfg!(target_os = "linux") { (Reach::Refused, Reach::Missing) } else { (Reach::Missing, Reach::Refused) };
    match err {
        keyring::Error::NoStorageAccess(cause) => {
            StoreError(format!("the OS keychain can't be accessed ({cause})"), no_access)
        }
        keyring::Error::PlatformFailure(cause) => StoreError(format!("the OS keychain failed ({cause})"), failure),
        keyring::Error::NoEntry => StoreError::other("no such keychain entry"),
        keyring::Error::BadEncoding(_) => StoreError::other("a keychain entry is not valid UTF-8"),
        keyring::Error::TooLong(attribute, limit) => {
            StoreError::other(format!("keychain {attribute} is longer than {limit}"))
        }
        keyring::Error::Invalid(attribute, reason) => {
            StoreError::other(format!("keychain {attribute} is invalid: {reason}"))
        }
        keyring::Error::Ambiguous(_) => StoreError::other("several keychain entries match"),
        _ => StoreError::other("the OS keychain failed"),
    }
}

/// No native keychain backend is built for this OS: every operation fails clearly instead of
/// silently keeping secrets in memory.
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
impl SecretStore for OsKeychain {
    fn get(&self, _name: &str) -> Result<Option<String>, StoreError> {
        Err(unsupported())
    }

    fn set(&self, _name: &str, _value: &str) -> Result<(), StoreError> {
        Err(unsupported())
    }

    fn delete(&self, _name: &str) -> Result<(), StoreError> {
        Err(unsupported())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn unsupported() -> StoreError {
    StoreError("there is no OS keychain backend for this platform".into(), Reach::Missing)
}

/// An in-memory store: for tests and offline demos. Nothing outlives the process.
#[derive(Default)]
pub(crate) struct MemoryStore {
    entries: Mutex<HashMap<String, String>>,
    /// When set, every operation fails with this message (simulates a locked or missing
    /// keychain).
    broken: Mutex<Option<(String, Reach)>>,
}

impl MemoryStore {
    #[cfg(test)]
    pub(crate) fn break_with(&self, message: &str) {
        self.break_as(message, Reach::Missing);
    }

    #[cfg(test)]
    pub(crate) fn break_as(&self, message: &str, reach: Reach) {
        *self.broken.lock().unwrap() = Some((message.to_string(), reach));
    }

    #[cfg(test)]
    pub(crate) fn names(&self) -> Vec<String> {
        let mut names: Vec<_> = self.entries.lock().unwrap().keys().cloned().collect();
        names.sort();
        names
    }

    #[cfg(test)]
    pub(crate) fn raw(&self, name: &str) -> Option<String> {
        self.entries.lock().unwrap().get(name).cloned()
    }

    fn check(&self) -> Result<(), StoreError> {
        match self.broken.lock().unwrap().as_ref() {
            Some((message, reach)) => Err(StoreError(message.clone(), *reach)),
            None => Ok(()),
        }
    }
}

impl SecretStore for MemoryStore {
    fn get(&self, name: &str) -> Result<Option<String>, StoreError> {
        self.check()?;
        Ok(self.entries.lock().unwrap().get(name).cloned())
    }

    fn set(&self, name: &str, value: &str) -> Result<(), StoreError> {
        self.check()?;
        self.entries.lock().unwrap().insert(name.to_string(), value.to_string());
        Ok(())
    }

    fn delete(&self, name: &str) -> Result<(), StoreError> {
        self.check()?;
        self.entries.lock().unwrap().remove(name);
        Ok(())
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos", target_os = "windows")))]
mod tests {
    use super::*;

    fn cause() -> Box<dyn std::error::Error + Send + Sync> {
        "test".into()
    }

    /// Which `keyring` error means no keychain (the encrypted file may be offered) and which a
    /// locked or refusing one, on the OS this runs on (D-090).
    #[test]
    fn keychain_errors_say_whether_the_keychain_is_missing_or_refusing_on_this_os() {
        let no_access = describe(keyring::Error::NoStorageAccess(cause())).1;
        let failure = describe(keyring::Error::PlatformFailure(cause())).1;
        if cfg!(target_os = "linux") {
            assert_eq!((no_access, failure), (Reach::Refused, Reach::Missing), "Secret Service: locked vs no service");
        } else {
            assert_eq!((no_access, failure), (Reach::Missing, Reach::Refused), "no keychain vs denied");
        }
        assert_eq!(describe(keyring::Error::NoEntry).1, Reach::Other);
    }
}
