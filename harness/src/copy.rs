//! Scratch directories for the sandbox (D-048): an empty one for "Sandbox (empty)", or a copy of
//! the launch directory for "Work on a copy". They live under `<data dir>/breacher/scratch`, one
//! per session; ones older than [`MAX_AGE`] are removed at start-up, unless a Breacher still works
//! in them ([`Held`]).
//!
//! The copy keeps symlinks as symlinks (never following them), skips sockets, FIFOs and device
//! nodes, keeps `.git`, and is refused up front past [`SIZE_CAP`].

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The largest directory "Work on a copy" copies, in bytes of regular files.
pub(crate) const SIZE_CAP: u64 = 2 * 1024 * 1024 * 1024;

/// Scratch directories older than this are removed at start-up.
pub(crate) const MAX_AGE: Duration = Duration::from_secs(3 * 24 * 60 * 60);

/// Creates a new, empty scratch directory under `root`, named after `kind`.
pub(crate) fn new_dir(root: &Path, kind: &str) -> io::Result<PathBuf> {
    fs::create_dir_all(root)?;
    let stamp = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let dir = root.join(format!("{kind}-{stamp}-{}", std::process::id()));
    fs::create_dir(&dir)?;
    Ok(dir)
}

/// Says a directory is in use for as long as it is kept: a locked file beside it (the agent
/// can write what is inside), which the system lets go however this Breacher ends.
#[derive(Debug)]
pub(crate) struct Held {
    dir: PathBuf,
    /// Taken only to close it before the file is removed.
    file: Option<File>,
}

impl Held {
    /// Holds `dir`; none, with a line in the log, when its lock can't be made.
    pub(crate) fn new(dir: &Path) -> Option<Self> {
        match lock_file(&lock_of(dir), true) {
            Ok(Some(file)) => Some(Self { dir: dir.to_path_buf(), file: Some(file) }),
            Ok(None) => None,
            Err(err) => {
                tracing::warn!("{} can't be marked as in use: {err}", dir.display());
                None
            }
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        // What stays is kept from now on, not from when the directory was last changed.
        if let Some(file) = self.file.take() {
            let _ = file.set_modified(SystemTime::now());
            // Closing the file isn't enough: a process being spawned right now has a copy of it until
            // it execs, and the lock lasts as long as any copy does.
            #[cfg(unix)]
            let _ = rustix::fs::flock(&file, rustix::fs::FlockOperation::Unlock);
        }
        if !self.dir.exists() {
            let _ = fs::remove_file(lock_of(&self.dir));
        }
    }
}

fn lock_of(dir: &Path) -> PathBuf {
    let mut name = dir.file_name().unwrap_or_default().to_os_string();
    name.push(".lock");
    dir.with_file_name(name)
}

/// Opens and locks the file at `path` until it is closed; `None` when another process has it.
pub(crate) fn lock_file(path: &Path, create: bool) -> io::Result<Option<File>> {
    let mut options = fs::OpenOptions::new();
    options.create(create).truncate(false).write(true);
    #[cfg(unix)]
    {
        let file = options.open(path)?;
        match rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(Some(file)),
            Err(err) if err == rustix::io::Errno::WOULDBLOCK => Ok(None),
            Err(err) => Err(err.into()),
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        /// `ERROR_SHARING_VIOLATION`.
        const SHARING_VIOLATION: i32 = 32;
        // Open with no sharing: nobody else can open it.
        match options.share_mode(0).open(path) {
            Ok(file) => Ok(Some(file)),
            Err(err) if err.raw_os_error() == Some(SHARING_VIOLATION) => Ok(None),
            Err(err) => Err(err),
        }
    }
}

/// Removes scratch directories under `root` last changed or used more than `max_age` ago.
pub(crate) fn remove_old(root: &Path, max_age: Duration) {
    let Some(cutoff) = SystemTime::now().checked_sub(max_age) else { return };
    remove_unused(root, cutoff, &|_| false);
}

/// Removes the directories under `root` that nobody holds and that were last changed or let go
/// before `cutoff`, except those `keep` says to, and the locks left without a directory.
pub(crate) fn remove_unused(root: &Path, cutoff: SystemTime, keep: &dyn Fn(&Path) -> bool) {
    let Ok(entries) = fs::read_dir(root) else { return };
    let old = |path: &Path| fs::metadata(path).and_then(|m| m.modified()).is_ok_and(|modified| modified < cutoff);
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_file() && path.extension().is_some_and(|ext| ext == "lock") {
            if !path.with_extension("").exists() && old(&path) && matches!(lock_file(&path, false), Ok(Some(_))) {
                let _ = fs::remove_file(&path);
            }
            continue;
        }
        if !kind.is_dir() || !old(&path) || keep(&path) {
            continue;
        }
        let lock = lock_of(&path);
        // One without a lock was made before there were any: its age decides.
        let locked = if lock.exists() {
            match lock_file(&lock, false) {
                Ok(Some(file)) if old(&lock) => Some(file),
                _ => continue,
            }
        } else {
            None
        };
        let _ = fs::remove_dir_all(&path);
        drop(locked);
        if !path.exists() {
            let _ = fs::remove_file(lock);
        }
    }
}

/// Copies the tree at `src` into the existing, empty directory `dst`.
pub(crate) fn copy_tree(src: &Path, dst: &Path) -> Result<(), String> {
    let size = tree_size(src).map_err(|err| format!("can't read {}: {err}", src.display()))?;
    if size > SIZE_CAP {
        return Err(format!(
            "this directory is too large to copy ({} MiB; the limit is {} MiB)",
            size / (1024 * 1024),
            SIZE_CAP / (1024 * 1024)
        ));
    }
    copy_entries(src, dst).map_err(|err| format!("copying {} failed: {err}", src.display()))
}

/// Bytes of regular files under `dir`, without following symlinks.
fn tree_size(dir: &Path) -> io::Result<u64> {
    let mut total = 0u64;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            total = total.saturating_add(tree_size(&entry.path())?);
        } else if kind.is_file() {
            total = total.saturating_add(entry.metadata()?.len());
        }
        if total > SIZE_CAP {
            break;
        }
    }
    Ok(total)
}

fn copy_entries(src: &Path, dst: &Path) -> io::Result<()> {
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let (from, to) = (entry.path(), dst.join(entry.file_name()));
        // `file_type` doesn't follow symlinks.
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            #[cfg(unix)]
            std::os::unix::fs::symlink(fs::read_link(&from)?, &to)?;
            // Windows needs the link's kind, and may refuse to make one (no Developer Mode): the
            // copy then fails with that error rather than following the link.
            #[cfg(windows)]
            {
                use std::os::windows::fs::FileTypeExt;
                if kind.is_symlink_dir() {
                    std::os::windows::fs::symlink_dir(fs::read_link(&from)?, &to)?;
                } else {
                    std::os::windows::fs::symlink_file(fs::read_link(&from)?, &to)?;
                }
            }
        } else if kind.is_dir() {
            fs::create_dir(&to)?;
            copy_entries(&from, &to)?;
        } else if kind.is_file() {
            fs::copy(&from, &to)?;
        }
        // Sockets, FIFOs and device nodes are skipped: opening a FIFO would block.
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn scratch(tag: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("breacher-copy-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    #[cfg(unix)]
    #[test]
    fn the_copy_keeps_files_dirs_and_links_and_skips_fifos() {
        let s = scratch("tree");
        let (src, dst) = (s.0.join("src"), s.0.join("dst"));
        fs::create_dir_all(src.join(".git/refs")).unwrap();
        fs::write(src.join("main.rs"), "fn main() {}").unwrap();
        fs::write(src.join(".git/HEAD"), "ref: refs/heads/main").unwrap();
        fs::write(s.0.join("outside.txt"), "secret").unwrap();
        std::os::unix::fs::symlink(s.0.join("outside.txt"), src.join("out-link")).unwrap();
        std::os::unix::fs::symlink("main.rs", src.join("in-link")).unwrap();
        let fifo = std::process::Command::new("mkfifo").arg(src.join("pipe")).status();
        fs::create_dir(&dst).unwrap();

        copy_tree(&src, &dst).expect("copies");

        assert_eq!(fs::read_to_string(dst.join("main.rs")).unwrap(), "fn main() {}");
        assert_eq!(fs::read_to_string(dst.join(".git/HEAD")).unwrap(), "ref: refs/heads/main");
        assert!(dst.join(".git/refs").is_dir());
        for link in ["out-link", "in-link"] {
            assert!(fs::symlink_metadata(dst.join(link)).unwrap().file_type().is_symlink(), "{link} stays a link");
        }
        assert_eq!(fs::read_link(dst.join("in-link")).unwrap(), PathBuf::from("main.rs"));
        if fifo.is_ok_and(|s| s.success()) {
            assert!(fs::symlink_metadata(dst.join("pipe")).is_err(), "the FIFO is skipped");
        }
        // Writing the copy leaves the original alone.
        fs::write(dst.join("main.rs"), "changed").unwrap();
        assert_eq!(fs::read_to_string(src.join("main.rs")).unwrap(), "fn main() {}");
    }

    #[test]
    fn new_dirs_are_empty_and_distinct_and_old_ones_go() {
        let s = scratch("dirs");
        let a = new_dir(&s.0, "copy").unwrap();
        let b = new_dir(&s.0, "empty").unwrap();
        assert_ne!(a, b);
        assert_eq!(fs::read_dir(&a).unwrap().count(), 0);
        remove_old(&s.0, MAX_AGE);
        assert!(a.is_dir() && b.is_dir(), "fresh directories stay");
        remove_old(&s.0, Duration::ZERO);
        assert!(!a.exists() && !b.exists(), "old directories go");
    }

    /// Another thread spawning a process copies every open file into it until it execs.
    #[cfg(unix)]
    #[test]
    fn letting_go_frees_the_lock_while_a_copy_of_its_file_is_still_open() {
        let s = scratch("copied");
        let dir = new_dir(&s.0, "copy").unwrap();
        let held = Held::new(&dir).expect("held");
        let copy = held.file.as_ref().unwrap().try_clone().unwrap();
        drop(held);
        assert!(lock_file(&lock_of(&dir), false).unwrap().is_some(), "still locked");
        drop(copy);
    }

    #[test]
    fn a_directory_in_use_stays_whatever_its_age_and_is_kept_from_when_it_is_let_go() {
        let s = scratch("held");
        let dir = new_dir(&s.0, "copy").unwrap();
        let held = Held::new(&dir).expect("held");
        let later = SystemTime::now() + 2 * MAX_AGE;
        remove_unused(&s.0, later, &|_| false);
        assert!(dir.is_dir(), "a running Breacher works there");
        // Everything looks four days old; quitting starts the count again.
        let old = SystemTime::now() - 2 * MAX_AGE;
        held.file.as_ref().unwrap().set_modified(old).unwrap();
        drop(held);
        let let_go = fs::metadata(lock_of(&dir)).unwrap().modified().unwrap();
        assert!(let_go > old + MAX_AGE, "the time it was let go is what counts");
        remove_unused(&s.0, later, &|_| false);
        assert!(!dir.exists());
        assert_eq!(fs::read_dir(&s.0).unwrap().count(), 0, "its lock goes too");
        // A lock whose directory is gone doesn't stay either.
        fs::write(s.0.join("copy-1-1.lock"), "").unwrap();
        remove_unused(&s.0, later, &|_| false);
        assert_eq!(fs::read_dir(&s.0).unwrap().count(), 0);
    }
}
