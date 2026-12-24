//! The encrypted-file fallback (D-090): where secrets live when there is no OS keychain
//! (headless Linux without a Secret Service), only once the user has agreed and chosen a
//! passphrase.
//!
//! The file holds the same flat map of entry names to values as the keychain, as JSON,
//! encrypted with AES-256-GCM under a key derived from the passphrase with PBKDF2-HMAC-SHA256
//! (both from `ring`, already a dependency). Layout:
//!
//! ```text
//! magic "BREACHERACC" | version (1) | iterations (u32, big-endian) | salt (16) | check (32) | nonce (12) | ciphertext + tag
//! ```
//!
//! * PBKDF2 gives 64 bytes: the first 32 are the AES key, the SHA-256 of the last 32 is `check`,
//!   so a wrong passphrase is told apart from a file that was changed.
//! * Everything before the ciphertext is the associated data, so the header can't be swapped.
//! * A new random nonce for every write; the salt stays for the file's life.
//! * Written to a new file in the same directory (0600 on Unix, holding only ciphertext), synced,
//!   then renamed over the old one: a crash leaves the old file or the new one, never half.
//! * A wrong passphrase, a truncated or a changed file each fail with their own message and
//!   leave the file as it is; nothing is ever written over a file that didn't open.
//! * The passphrase is never stored; the derived key is kept in memory for the session.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::digest::{SHA256, digest};
use ring::pbkdf2;
use ring::rand::{SecureRandom, SystemRandom};
use zeroize::{Zeroize, Zeroizing};

use breacher_contracts::Secret;

use super::store::{SecretStore, StoreError};

const MAGIC: &[u8; 11] = b"BREACHERACC";
const FORMAT: u8 = 1;
const SALT_LEN: usize = 16;
const CHECK_LEN: usize = 32;
const HEADER_LEN: usize = MAGIC.len() + 1 + 4 + SALT_LEN + CHECK_LEN + NONCE_LEN;
const TAG_LEN: usize = 16;
/// PBKDF2 iterations for a new file (OWASP's figure for PBKDF2-HMAC-SHA256).
const ITERATIONS: u32 = 600_000;
/// The fewest iterations a file may claim.
#[cfg(not(test))]
const MIN_ITERATIONS: u32 = 100_000;
#[cfg(test)]
const MIN_ITERATIONS: u32 = 1;

/// Why the file couldn't be opened or created. In words, never with a secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OpenError {
    WrongPassphrase,
    Truncated,
    Changed,
    NotOurs,
    Exists,
    Missing,
    Io(String),
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::WrongPassphrase => "the passphrase is wrong",
            Self::Truncated => "the accounts file is truncated; it was left as it is",
            Self::Changed => {
                "the accounts file was changed or damaged (it fails its integrity check); it was left as it is"
            }
            Self::NotOurs => "the file isn't a Breacher accounts file; it was left as it is",
            Self::Exists => "an accounts file already exists there; open it with its passphrase instead",
            Self::Missing => "there is no accounts file there yet",
            Self::Io(why) => why,
        })
    }
}

/// The key and the file it opens.
pub(crate) struct EncryptedFile {
    path: PathBuf,
    key: LessSafeKey,
    /// The header up to the nonce: magic, version, iterations, salt, check.
    fixed: Vec<u8>,
    /// Serialises writes within the process (other processes: the accounts lock).
    write: Mutex<()>,
}

impl std::fmt::Debug for EncryptedFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EncryptedFile").field("path", &self.path).finish_non_exhaustive()
    }
}

impl EncryptedFile {
    /// Creates a new, empty file. Refuses to replace one.
    pub(crate) fn create(path: &Path, passphrase: &Secret) -> Result<Self, OpenError> {
        Self::create_with(path, passphrase, ITERATIONS)
    }

    pub(crate) fn create_with(path: &Path, passphrase: &Secret, iterations: u32) -> Result<Self, OpenError> {
        if path.exists() {
            return Err(OpenError::Exists);
        }
        let mut salt = [0u8; SALT_LEN];
        SystemRandom::new()
            .fill(&mut salt)
            .map_err(|_| OpenError::Io("the system's random source is unavailable".into()))?;
        let (key, check) = derive(passphrase, &salt, iterations)?;
        let mut fixed = Vec::with_capacity(HEADER_LEN - NONCE_LEN);
        fixed.extend_from_slice(MAGIC);
        fixed.push(FORMAT);
        fixed.extend_from_slice(&iterations.to_be_bytes());
        fixed.extend_from_slice(&salt);
        fixed.extend_from_slice(&check);
        let file = Self { path: path.to_path_buf(), key, fixed, write: Mutex::new(()) };
        file.write_map(&BTreeMap::new())?;
        Ok(file)
    }

    /// Opens an existing file with its passphrase, checking it decrypts.
    pub(crate) fn open(path: &Path, passphrase: &Secret) -> Result<Self, OpenError> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Err(OpenError::Missing),
            Err(err) => return Err(OpenError::Io(format!("couldn't read {}: {err}", path.display()))),
        };
        if bytes.len() < MAGIC.len() || &bytes[..MAGIC.len()] != MAGIC {
            return Err(if MAGIC.starts_with(&bytes) { OpenError::Truncated } else { OpenError::NotOurs });
        }
        if bytes.len() < HEADER_LEN + TAG_LEN {
            return Err(OpenError::Truncated);
        }
        if bytes[MAGIC.len()] != FORMAT {
            return Err(OpenError::NotOurs);
        }
        let at = MAGIC.len() + 1;
        let iterations = u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
        if iterations < MIN_ITERATIONS {
            return Err(OpenError::Changed);
        }
        let salt = &bytes[at + 4..at + 4 + SALT_LEN];
        let stored_check = &bytes[at + 4 + SALT_LEN..at + 4 + SALT_LEN + CHECK_LEN];
        let (key, check) = derive(passphrase, salt, iterations)?;
        if check.as_slice() != stored_check {
            return Err(OpenError::WrongPassphrase);
        }
        let file = Self {
            path: path.to_path_buf(),
            key,
            fixed: bytes[..HEADER_LEN - NONCE_LEN].to_vec(),
            write: Mutex::new(()),
        };
        file.decrypt(bytes)?;
        Ok(file)
    }

    fn read_map(&self) -> Result<BTreeMap<String, String>, OpenError> {
        let bytes = std::fs::read(&self.path)
            .map_err(|err| OpenError::Io(format!("couldn't read {}: {err}", self.path.display())))?;
        if bytes.len() < HEADER_LEN + TAG_LEN {
            return Err(OpenError::Truncated);
        }
        if bytes[..HEADER_LEN - NONCE_LEN] != self.fixed[..] {
            // Another passphrase or salt: the file was replaced since it was opened.
            return Err(OpenError::Changed);
        }
        self.decrypt(bytes)
    }

    fn decrypt(&self, mut bytes: Vec<u8>) -> Result<BTreeMap<String, String>, OpenError> {
        let nonce = Nonce::try_assume_unique_for_key(&bytes[HEADER_LEN - NONCE_LEN..HEADER_LEN])
            .map_err(|_| OpenError::Changed)?;
        let (header, sealed) = bytes.split_at_mut(HEADER_LEN);
        let plain = self.key.open_in_place(nonce, Aad::from(&*header), sealed).map_err(|_| OpenError::Changed)?;
        let parsed = serde_json::from_slice(plain).map_err(|_| OpenError::Changed);
        plain.zeroize();
        parsed
    }

    fn write_map(&self, map: &BTreeMap<String, String>) -> Result<(), OpenError> {
        let mut nonce = [0u8; NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| OpenError::Io("the system's random source is unavailable".into()))?;
        let mut header = self.fixed.clone();
        header.extend_from_slice(&nonce);
        let mut sealed =
            Zeroizing::new(serde_json::to_vec(map).map_err(|_| OpenError::Io("couldn't encode the accounts".into()))?);
        self.key
            .seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(&header[..]), &mut *sealed)
            .map_err(|_| OpenError::Io("couldn't encrypt the accounts".into()))?;
        let mut bytes = header;
        bytes.extend_from_slice(&sealed);
        replace(&self.path, &bytes)
            .map_err(|err| OpenError::Io(format!("couldn't write {}: {err}", self.path.display())))
    }
}

/// Writes `bytes` to a new file next to `path` (owner-only on Unix), syncs it and renames it
/// over `path`.
fn replace(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut tag = [0u8; 8];
    SystemRandom::new().fill(&mut tag).map_err(|_| std::io::Error::other("no random source"))?;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let temp = dir.join(format!(".{name}.{}.new", tag.iter().map(|b| format!("{b:02x}")).collect::<String>()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = (|| {
        let mut file = options.open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&temp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

fn derive(passphrase: &Secret, salt: &[u8], iterations: u32) -> Result<(LessSafeKey, [u8; 32]), OpenError> {
    let iterations = NonZeroU32::new(iterations).ok_or(OpenError::Changed)?;
    let mut out = Zeroizing::new([0u8; 64]);
    pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA256, iterations, salt, passphrase.expose().as_bytes(), &mut *out);
    let key = UnboundKey::new(&AES_256_GCM, &out[..32]).map_err(|_| OpenError::Io("couldn't make the key".into()))?;
    let mut check = [0u8; 32];
    check.copy_from_slice(digest(&SHA256, &out[32..]).as_ref());
    Ok((LessSafeKey::new(key), check))
}

impl SecretStore for EncryptedFile {
    fn get(&self, name: &str) -> Result<Option<String>, StoreError> {
        let mut map = self.read_map().map_err(|err| StoreError::other(err.to_string()))?;
        let value = map.remove(name);
        for other in map.values_mut() {
            other.zeroize();
        }
        Ok(value)
    }

    fn set(&self, name: &str, value: &str) -> Result<(), StoreError> {
        let _guard = self.write.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut map = self.read_map().map_err(|err| StoreError::other(err.to_string()))?;
        map.insert(name.to_string(), value.to_string());
        let written = self.write_map(&map).map_err(|err| StoreError::other(err.to_string()));
        for value in map.values_mut() {
            value.zeroize();
        }
        written
    }

    fn delete(&self, name: &str) -> Result<(), StoreError> {
        let _guard = self.write.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut map = self.read_map().map_err(|err| StoreError::other(err.to_string()))?;
        if map.remove(name).is_none() {
            return Ok(());
        }
        let written = self.write_map(&map).map_err(|err| StoreError::other(err.to_string()));
        for value in map.values_mut() {
            value.zeroize();
        }
        written
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAST: u32 = 1_000;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("breacher-enc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("accounts.enc")
    }

    fn pass(text: &str) -> Secret {
        Secret::new(text)
    }

    #[test]
    fn round_trips_and_never_holds_plain_text() {
        let path = scratch("round");
        let file = EncryptedFile::create_with(&path, &pass("correct horse"), FAST).unwrap();
        file.set("breacher/gemini/work", "AIza-secret-value-0001").unwrap();
        file.set("breacher/_registry", "{\"version\":2}").unwrap();
        let reopened = EncryptedFile::open(&path, &pass("correct horse")).unwrap();
        assert_eq!(reopened.get("breacher/gemini/work").unwrap().as_deref(), Some("AIza-secret-value-0001"));
        reopened.delete("breacher/gemini/work").unwrap();
        assert_eq!(file.get("breacher/gemini/work").unwrap(), None, "both handles read the file");
        let raw = std::fs::read(&path).unwrap();
        assert!(!raw.windows(6).any(|w| w == b"secret" || w == b"_regis"), "nothing in plain text");
        let dir = path.parent().unwrap();
        let names: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, [std::ffi::OsString::from("accounts.enc")], "no temporary file is left");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn a_wrong_passphrase_a_truncated_and_a_changed_file_each_fail_and_keep_the_file() {
        let path = scratch("fail");
        let file = EncryptedFile::create_with(&path, &pass("right"), FAST).unwrap();
        file.set("breacher/x/y", "value-1234").unwrap();
        let good = std::fs::read(&path).unwrap();

        assert_eq!(EncryptedFile::open(&path, &pass("wrong")).unwrap_err(), OpenError::WrongPassphrase);
        assert_eq!(std::fs::read(&path).unwrap(), good, "a wrong passphrase writes nothing");

        // Each byte of the ciphertext or the header, flipped, is caught.
        for at in [HEADER_LEN + 2, good.len() - 1, HEADER_LEN - 3] {
            let mut bad = good.clone();
            bad[at] ^= 0x01;
            std::fs::write(&path, &bad).unwrap();
            assert_eq!(EncryptedFile::open(&path, &pass("right")).unwrap_err(), OpenError::Changed, "byte {at}");
            assert_eq!(std::fs::read(&path).unwrap(), bad, "left as it is");
        }
        // A changed salt or check reads as a wrong passphrase: it is part of what's derived.
        let mut bad = good.clone();
        bad[MAGIC.len() + 6] ^= 0x01;
        std::fs::write(&path, &bad).unwrap();
        assert_eq!(EncryptedFile::open(&path, &pass("right")).unwrap_err(), OpenError::WrongPassphrase);

        for len in [3, HEADER_LEN, good.len() - 1] {
            std::fs::write(&path, &good[..len]).unwrap();
            let err = EncryptedFile::open(&path, &pass("right")).unwrap_err();
            assert!(matches!(err, OpenError::Truncated | OpenError::Changed), "{len}: {err:?}");
            if len <= HEADER_LEN {
                assert_eq!(err, OpenError::Truncated, "{len}");
            }
        }
        std::fs::write(&path, b"{\"plain\":\"json\"}").unwrap();
        assert_eq!(EncryptedFile::open(&path, &pass("right")).unwrap_err(), OpenError::NotOurs);

        std::fs::write(&path, &good).unwrap();
        assert_eq!(
            EncryptedFile::open(&path, &pass("right")).unwrap().get("breacher/x/y").unwrap().as_deref(),
            Some("value-1234")
        );
        assert_eq!(EncryptedFile::create_with(&path, &pass("other"), FAST).unwrap_err(), OpenError::Exists);
        assert_eq!(std::fs::read(&path).unwrap(), good, "creating never replaces a file");
    }

    #[test]
    fn a_file_replaced_after_opening_is_not_written_over() {
        let path = scratch("swap");
        let file = EncryptedFile::create_with(&path, &pass("one"), FAST).unwrap();
        std::fs::remove_file(&path).unwrap();
        let other = EncryptedFile::create_with(&path, &pass("two"), FAST).unwrap();
        other.set("k", "v").unwrap();
        let theirs = std::fs::read(&path).unwrap();
        assert!(file.set("k", "mine").is_err(), "another salt and key: refused");
        assert_eq!(std::fs::read(&path).unwrap(), theirs);
    }
}
