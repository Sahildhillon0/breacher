//! The lock that keeps two Breacher instances from changing the accounts at once (D-088).
//!
//! The keychain has no compare-and-swap, so re-reading and retrying can't close the gap between
//! a read and a write. Every read-modify-write of the registry and of the encrypted file runs
//! under an OS advisory lock on one file (`flock` on Unix, `LockFileEx` on Windows, through
//! `fd-lock`); the OS drops it when the process ends, so a crashed instance never holds it.

use std::fs::OpenOptions;
use std::path::Path;

use breacher_contracts::CredentialsError;

/// Runs `f` holding the exclusive lock on `path` (created if missing; it stays empty).
pub(crate) fn exclusive<T>(
    path: &Path,
    f: impl FnOnce() -> Result<T, CredentialsError>,
) -> Result<T, CredentialsError> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|err| failed(path, &err))?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|err| failed(path, &err))?;
    let mut lock = fd_lock::RwLock::new(file);
    let _held = lock.write().map_err(|err| failed(path, &err))?;
    f()
}

fn failed(path: &Path, err: &std::io::Error) -> CredentialsError {
    CredentialsError::Storage(format!("couldn't lock the accounts ({}): {err}", path.display()))
}
