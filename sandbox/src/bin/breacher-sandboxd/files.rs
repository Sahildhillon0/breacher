//! `ReadFile`, `WriteFile`, `Patch` and `ListDir`, done by the daemon itself, beneath the
//! workspace only.
//!
//! A path is first checked as text ([`relative`]): an absolute path is refused unless it is
//! under `/workspace`, and `..` is refused anywhere. It is then opened with
//! `openat2(RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS)` relative to a descriptor for the workspace
//! root, so the kernel refuses any resolution (an absolute symlink, a `..` inside a symlink, a
//! `/proc` magic link) that would leave it. Directories created on the way to a written file
//! are walked one component at a time with symlinks refused.

use std::io::{Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, ResolveFlags};
use rustix::io::Errno;

use breacher_contracts::{DirEntry, Edit, Outcome};

use crate::patch;

/// Where the workspace is mounted inside the sandbox.
pub(crate) const WORKSPACE: &str = "/workspace";

const BENEATH: ResolveFlags = ResolveFlags::BENEATH.union(ResolveFlags::NO_MAGICLINKS);

/// Opens the workspace root; every other path is resolved beneath this descriptor.
pub(crate) fn open_root(path: &str) -> std::io::Result<OwnedFd> {
    Ok(rustix::fs::open(path, OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())?)
}

/// The workspace-relative form of `path` (`"."` for the root), or why it is refused.
pub(crate) fn relative(path: &str) -> Result<String, &'static str> {
    if path.contains('\0') {
        return Err("the path contains a NUL byte");
    }
    let rest = match path.strip_prefix(WORKSPACE) {
        Some("") => "",
        Some(rest) if rest.starts_with('/') => rest,
        _ if path.starts_with('/') => return Err("absolute paths outside /workspace are refused"),
        _ => path,
    };
    let mut parts = Vec::new();
    for part in rest.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err("`..` is not allowed in paths"),
            part => parts.push(part),
        }
    }
    Ok(if parts.is_empty() { ".".into() } else { parts.join("/") })
}

/// Reads a UTF-8 text file of at most `cap` bytes.
pub(crate) fn read(root: &OwnedFd, path: &str, cap: u64) -> Outcome {
    let rel = match relative(path) {
        Ok(rel) => rel,
        Err(why) => return failed(why),
    };
    let fd = match rustix::fs::openat2(
        root,
        rel.as_str(),
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
        BENEATH,
    ) {
        Ok(fd) => fd,
        Err(err) => return failed(errno_words(err)),
    };
    match rustix::fs::fstat(&fd) {
        Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::Directory => return failed("that is a directory"),
        Ok(st) if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile => {
            return failed("that is not a regular file");
        }
        Ok(st) if st.st_size as u64 > cap => {
            return failed(format!("the file is too large to read ({} bytes, limit {cap})", st.st_size));
        }
        Ok(_) => {}
        Err(err) => return failed(errno_words(err)),
    }
    let mut bytes = Vec::new();
    if let Err(err) = std::fs::File::from(fd).take(cap + 1).read_to_end(&mut bytes) {
        return failed(err.to_string());
    }
    if bytes.len() as u64 > cap {
        return failed(format!("the file is too large to read (limit {cap} bytes)"));
    }
    let hash = patch::hash(&bytes);
    match String::from_utf8(bytes) {
        Ok(content) => Outcome::File { content, hash },
        Err(_) => failed("the file is not UTF-8 text"),
    }
}

/// Applies a patch to an existing regular file, never through a symbolic link (the file's own
/// name included): all the edits or none, then a new file beside it, with the same mode, is
/// renamed over it.
pub(crate) fn patch(root: &OwnedFd, path: &str, edits: &[Edit], expected: &str, cap: u64) -> Outcome {
    let rel = match relative(path) {
        Ok(rel) => rel,
        Err(why) => return failed(why),
    };
    if rel == "." {
        return failed("that is the workspace root");
    }
    let mut parts: Vec<&str> = rel.split('/').collect();
    let Some(name) = parts.pop() else { return failed("that is the workspace root") };
    let mut dir: Option<OwnedFd> = None;
    for part in parts {
        let at = dir.as_ref().map_or(root.as_fd(), |d| d.as_fd());
        match open_dir_step(at, part) {
            Ok(fd) => dir = Some(fd),
            Err(err) => return failed(errno_words(err)),
        }
    }
    let at = dir.as_ref().map_or(root.as_fd(), |d| d.as_fd());
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let fd = match rustix::fs::openat2(at, name, flags, Mode::empty(), BENEATH | ResolveFlags::NO_SYMLINKS) {
        Ok(fd) => fd,
        Err(Errno::LOOP) => {
            return failed("that is a symbolic link, which a patch doesn't follow: patch the file it points to");
        }
        Err(err) => return failed(errno_words(err)),
    };
    let before = match rustix::fs::fstat(&fd) {
        Ok(st) if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile => {
            return failed("that is not a regular file");
        }
        Ok(st) if st.st_size as u64 > cap => {
            return failed(format!("the file is too large to patch ({} bytes, limit {cap})", st.st_size));
        }
        Ok(st) => st,
        Err(err) => return failed(errno_words(err)),
    };
    let mut old = Vec::new();
    if let Err(err) = std::fs::File::from(fd).take(cap + 1).read_to_end(&mut old) {
        return failed(err.to_string());
    }
    let new = match patch::apply(&old, edits, expected) {
        Ok(new) => new,
        Err(why) => return failed(why),
    };
    if new.len() as u64 > cap {
        return failed(format!("the patched file would be too large ({} bytes, limit {cap})", new.len()));
    }
    let (temp, out) = match create_beside(at) {
        Ok(created) => created,
        Err(err) => return failed(errno_words(err)),
    };
    let written = fill(out, before.st_mode, &new);
    // The file must still be the one read: not changed or swapped meanwhile.
    let same = match rustix::fs::statat(at, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(now) => {
            now.st_ino == before.st_ino
                && now.st_size == before.st_size
                && now.st_mtime == before.st_mtime
                && now.st_mtime_nsec == before.st_mtime_nsec
        }
        Err(_) => false,
    };
    let result = match (written, same) {
        (Err(err), _) => Err(err.to_string()),
        (Ok(()), false) => Err("the file changed while it was being patched, so nothing was changed".to_string()),
        (Ok(()), true) => rustix::fs::renameat(at, temp.as_str(), at, name).map_err(errno_words),
    };
    match result {
        Ok(()) => Outcome::Patched { diff: patch::unified(&rel, &old, &new), hash: patch::hash(&new) },
        Err(why) => {
            let _ = rustix::fs::unlinkat(at, temp.as_str(), AtFlags::empty());
            failed(why)
        }
    }
}

/// Creates a temporary file in the directory `at`, to be renamed over a file there. A name that is
/// taken (the agent may have put a file there) is skipped for the next.
fn create_beside(at: BorrowedFd<'_>) -> rustix::io::Result<(String, OwnedFd)> {
    static TEMP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let create = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut tries = 0;
    loop {
        let n = TEMP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let temp = format!(".breacher-patch-{}-{n}", rustix::process::getpid().as_raw_nonzero());
        match rustix::fs::openat2(at, temp.as_str(), create, Mode::from_raw_mode(0o600), BENEATH) {
            Ok(out) => return Ok((temp, out)),
            Err(Errno::EXIST) if tries < 16 => tries += 1,
            Err(err) => return Err(err),
        }
    }
}

/// Gives the temporary file `out` the mode of the file it will replace (its `st_mode`), and
/// `content`.
fn fill(out: OwnedFd, st_mode: u32, content: &[u8]) -> std::io::Result<()> {
    rustix::fs::fchmod(&out, Mode::from_raw_mode(st_mode & 0o7777))?;
    std::fs::File::from(out).write_all(content)
}

/// Replaces the regular file `name` in `at`, open for writing as `old`, by a new file renamed over
/// it, so a full disk or a killed daemon leaves it as it was.
fn replace(at: BorrowedFd<'_>, name: &str, old: OwnedFd, st_mode: u32, content: &[u8]) -> Result<(), String> {
    let (temp, out) = match create_beside(at) {
        Ok(created) => created,
        // A directory that takes no new file: the file itself can still be written.
        Err(Errno::ACCESS | Errno::PERM | Errno::ROFS) => {
            rustix::fs::ftruncate(&old, 0).map_err(errno_words)?;
            return std::fs::File::from(old).write_all(content).map_err(|err| err.to_string());
        }
        Err(err) => return Err(errno_words(err)),
    };
    let result = fill(out, st_mode, content)
        .map_err(|err| err.to_string())
        .and_then(|()| rustix::fs::renameat(at, temp.as_str(), at, name).map_err(errno_words));
    if result.is_err() {
        let _ = rustix::fs::unlinkat(at, temp.as_str(), AtFlags::empty());
    }
    result
}

/// Creates a file, with its parent directories, or replaces an existing one whole.
pub(crate) fn write(root: &OwnedFd, path: &str, content: &str, cap: u64) -> Outcome {
    if content.len() as u64 > cap {
        return failed(format!("the content is too large to write ({} bytes, limit {cap})", content.len()));
    }
    let rel = match relative(path) {
        Ok(rel) => rel,
        Err(why) => return failed(why),
    };
    if rel == "." {
        return failed("that is the workspace root");
    }
    let mut parts: Vec<&str> = rel.split('/').collect();
    let Some(name) = parts.pop() else { return failed("that is the workspace root") };
    let mut dir: Option<OwnedFd> = None;
    for part in parts {
        let at = dir.as_ref().map_or(root.as_fd(), |d| d.as_fd());
        let next = match open_dir_step(at, part) {
            Err(Errno::NOENT) => match rustix::fs::mkdirat(at, part, Mode::from_raw_mode(0o755)) {
                Ok(()) | Err(Errno::EXIST) => open_dir_step(at, part),
                Err(err) => Err(err),
            },
            other => other,
        };
        match next {
            Ok(fd) => dir = Some(fd),
            Err(err) => return failed(errno_words(err)),
        }
    }
    let at = dir.as_ref().map_or(root.as_fd(), |d| d.as_fd());
    // Opened before it is replaced: a rename alone would also replace a symbolic link, or a file
    // that may not be written.
    let flags = OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let (fd, new) = match rustix::fs::openat2(at, name, flags, Mode::empty(), BENEATH) {
        Ok(fd) => (fd, false),
        Err(Errno::NOENT) => {
            let create = flags | OFlags::CREATE | OFlags::TRUNC;
            match rustix::fs::openat2(at, name, create, Mode::from_raw_mode(0o644), BENEATH) {
                Ok(fd) => (fd, true),
                Err(err) => return failed(errno_words(err)),
            }
        }
        Err(err) => return failed(errno_words(err)),
    };
    let st_mode = match rustix::fs::fstat(&fd) {
        Ok(st) if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile => {
            return failed("that is not a regular file");
        }
        Ok(st) => st.st_mode,
        Err(err) => return failed(errno_words(err)),
    };
    let written = if new {
        std::fs::File::from(fd).write_all(content.as_bytes()).map_err(|err| err.to_string())
    } else {
        replace(at, name, fd, st_mode, content.as_bytes())
    };
    match written {
        Ok(()) => Outcome::Written { bytes: content.len() as u64 },
        Err(why) => failed(why),
    }
}

/// One directory component, never through a symlink.
fn open_dir_step(at: impl AsFd, name: &str) -> rustix::io::Result<OwnedFd> {
    rustix::fs::openat2(
        at,
        name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        BENEATH | ResolveFlags::NO_SYMLINKS,
    )
}

/// Lists a directory, sorted by name. Symlinks are listed as themselves, not followed.
pub(crate) fn list(root: &OwnedFd, path: &str) -> Outcome {
    let rel = match relative(path) {
        Ok(rel) => rel,
        Err(why) => return failed(why),
    };
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let fd = match rustix::fs::openat2(root, rel.as_str(), flags, Mode::empty(), BENEATH) {
        Ok(fd) => fd,
        Err(err) => return failed(errno_words(err)),
    };
    let dir = match Dir::read_from(&fd) {
        Ok(dir) => dir,
        Err(err) => return failed(errno_words(err)),
    };
    let mut entries = Vec::new();
    for entry in dir {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => return failed(errno_words(err)),
        };
        let name = entry.file_name();
        if name == c"." || name == c".." {
            continue;
        }
        let st = rustix::fs::statat(&fd, name, AtFlags::SYMLINK_NOFOLLOW).ok();
        let kind = st.as_ref().map(|st| FileType::from_raw_mode(st.st_mode));
        let is_dir = kind == Some(FileType::Directory);
        let size = match (kind, st) {
            (Some(FileType::RegularFile), Some(st)) => Some(st.st_size as u64),
            _ => None,
        };
        entries.push(DirEntry { name: name.to_string_lossy().into_owned(), is_dir, size });
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Outcome::Listing { entries }
}

/// Checks `cwd` is a directory beneath the workspace and returns its path inside the sandbox.
pub(crate) fn working_dir(root: &OwnedFd, cwd: Option<&str>) -> Result<String, String> {
    let rel = relative(cwd.unwrap_or(".")).map_err(str::to_owned)?;
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
    rustix::fs::openat2(root, rel.as_str(), flags, Mode::empty(), BENEATH).map_err(errno_words)?;
    Ok(if rel == "." { WORKSPACE.into() } else { format!("{WORKSPACE}/{rel}") })
}

fn failed(message: impl Into<String>) -> Outcome {
    Outcome::Failed { message: message.into() }
}

fn errno_words(err: Errno) -> String {
    match err {
        Errno::NOENT => "no such file or directory".into(),
        Errno::XDEV => "the path leads outside the workspace".into(),
        Errno::LOOP => "the path goes through a symbolic link, which is not followed here".into(),
        Errno::NOTDIR => "a part of the path is not a directory".into(),
        Errno::ISDIR => "that is a directory".into(),
        Errno::ACCESS | Errno::PERM => "permission denied".into(),
        Errno::EXIST => "it already exists".into(),
        Errno::NOSPC | Errno::DQUOT => "no space left".into(),
        Errno::FBIG => "the file is too large".into(),
        other => std::io::Error::from(other).to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    use super::*;

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// `<tmp>/ws` (the root) and `<tmp>/outside/secret.txt` (must stay unreachable).
    fn scratch(tag: &str) -> (Scratch, OwnedFd) {
        let base = std::env::temp_dir().join(format!("breacher-sandboxd-files-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("ws")).unwrap();
        std::fs::create_dir_all(base.join("outside")).unwrap();
        std::fs::write(base.join("outside/secret.txt"), "secret").unwrap();
        let root = open_root(base.join("ws").to_str().unwrap()).unwrap();
        (Scratch(base), root)
    }

    fn is_failed(o: &Outcome) -> bool {
        matches!(o, Outcome::Failed { .. })
    }

    #[test]
    fn relative_paths_are_normalised() {
        assert_eq!(relative("").unwrap(), ".");
        assert_eq!(relative(".").unwrap(), ".");
        assert_eq!(relative("./a//b/./c/").unwrap(), "a/b/c");
        assert_eq!(relative("/workspace").unwrap(), ".");
        assert_eq!(relative("/workspace/").unwrap(), ".");
        assert_eq!(relative("/workspace/src/main.rs").unwrap(), "src/main.rs");
    }

    #[test]
    fn escaping_paths_are_refused_as_text() {
        for bad in [
            "/etc/passwd",
            "/",
            "/workspacex/a",
            "/tmp/a",
            "..",
            "../x",
            "a/../../x",
            "a/..",
            "/workspace/../etc",
            "a\0b",
        ] {
            assert!(relative(bad).is_err(), "{bad:?} must be refused");
        }
    }

    #[test]
    fn writes_create_folders_and_read_back() {
        let (s, root) = scratch("rw");
        assert_eq!(write(&root, "a/b/c.txt", "hi", 100), Outcome::Written { bytes: 2 });
        assert_eq!(std::fs::read_to_string(s.0.join("ws/a/b/c.txt")).unwrap(), "hi");
        let hi = Outcome::File { content: "hi".into(), hash: patch::hash(b"hi") };
        assert_eq!(read(&root, "a/b/c.txt", 100), hi);
        assert_eq!(read(&root, "/workspace/a/b/c.txt", 100), hi);
        match list(&root, "a") {
            Outcome::Listing { entries } => {
                assert_eq!(entries, vec![DirEntry { name: "b".into(), is_dir: true, size: None }])
            }
            other => panic!("{other:?}"),
        }
        match list(&root, "") {
            Outcome::Listing { entries } => assert_eq!(entries.len(), 1),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_write_replaces_an_existing_file_whole() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let (s, root) = scratch("replace");
        let path = s.0.join("ws/run.sh");
        std::fs::write(&path, "old contents").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o751)).unwrap();
        let before = std::fs::File::open(&path).unwrap();
        assert_eq!(write(&root, "run.sh", "new", 100), Outcome::Written { bytes: 3 });
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o7777, 0o751, "the mode is kept");
        // The old file was never opened to be cut short: a write that fails leaves it whole.
        assert_eq!(std::io::read_to_string(before).unwrap(), "old contents");
        assert_eq!(std::fs::read_dir(s.0.join("ws")).unwrap().count(), 1, "no temporary file is left");

        // Root may write anything, so the rest says nothing there.
        if rustix::process::geteuid().is_root() {
            return;
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        assert!(is_failed(&write(&root, "run.sh", "pwned", 100)), "a read-only file stays refused");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        // A file that may be written, in a directory that takes no new file.
        let dir = s.0.join("ws/shut");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("f"), "a longer old text").unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let written = write(&root, "shut/f", "new", 100);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(written, Outcome::Written { bytes: 3 });
        assert_eq!(std::fs::read_to_string(dir.join("f")).unwrap(), "new");
    }

    #[test]
    fn caps_and_kinds_are_enforced() {
        let (_s, root) = scratch("caps");
        assert!(is_failed(&write(&root, "big.txt", "0123456789", 5)));
        assert_eq!(write(&root, "ok.txt", "0123456789", 10), Outcome::Written { bytes: 10 });
        assert!(is_failed(&read(&root, "ok.txt", 5)));
        assert!(is_failed(&read(&root, "missing.txt", 5)));
        assert!(is_failed(&write(&root, ".", "x", 5)));
        std::fs::create_dir_all(_s.0.join("ws/d")).unwrap();
        assert!(is_failed(&read(&root, "d", 5)));
        std::fs::write(_s.0.join("ws/bin"), [0xff, 0xfe]).unwrap();
        assert!(is_failed(&read(&root, "bin", 5)));
    }

    #[test]
    fn symlinks_out_of_the_workspace_are_refused() {
        let (s, root) = scratch("links");
        let ws = s.0.join("ws");
        symlink(s.0.join("outside/secret.txt"), ws.join("abs")).unwrap();
        symlink("../outside/secret.txt", ws.join("rel")).unwrap();
        symlink(s.0.join("outside"), ws.join("dir")).unwrap();
        symlink("/proc/self/root/etc/hostname", ws.join("magic")).unwrap();
        for link in ["abs", "rel", "dir/secret.txt", "magic"] {
            assert!(is_failed(&read(&root, link, 100)), "reading {link} must fail");
            assert!(is_failed(&write(&root, link, "pwned", 100)), "writing {link} must fail");
        }
        assert!(is_failed(&write(&root, "dir/new.txt", "pwned", 100)));
        assert!(is_failed(&list(&root, "dir")));
        assert_eq!(std::fs::read_to_string(s.0.join("outside/secret.txt")).unwrap(), "secret");
        assert!(!s.0.join("outside/new.txt").exists());
    }

    fn edit(search: &str, replace: &str) -> Vec<Edit> {
        vec![Edit { search: search.into(), replace: replace.into() }]
    }

    #[test]
    fn patches_replace_the_file_and_keep_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let (s, root) = scratch("patch");
        let path = s.0.join("ws/run.sh");
        std::fs::write(&path, "echo one\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o751)).unwrap();
        let ino = std::fs::metadata(&path).map(|m| std::os::unix::fs::MetadataExt::ino(&m)).unwrap();
        let o = patch(&root, "run.sh", &edit("one", "two"), &patch::hash(b"echo one\n"), 100);
        assert!(
            matches!(&o, Outcome::Patched { diff, hash } if diff.contains("+echo two") && *hash == patch::hash(b"echo two\n")),
            "{o:?}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "echo two\n");
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o7777, 0o751, "the mode is kept");
        assert_ne!(std::os::unix::fs::MetadataExt::ino(&meta), ino, "replaced, not written into");
        let leftovers: Vec<_> = std::fs::read_dir(s.0.join("ws")).unwrap().collect();
        assert_eq!(leftovers.len(), 1, "no temporary file is left");
        // A stale hash changes nothing.
        assert!(is_failed(&patch(&root, "run.sh", &edit("two", "three"), &patch::hash(b"echo one\n"), 100)));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "echo two\n");
        assert!(
            is_failed(&patch(
                &root,
                "run.sh",
                &edit("two", "x".repeat(200).as_str()),
                &patch::hash(b"echo two\n"),
                100
            )),
            "the cap"
        );
    }

    #[test]
    fn patches_never_follow_links() {
        let (s, root) = scratch("patchlinks");
        let ws = s.0.join("ws");
        std::fs::write(ws.join("real.txt"), "keep\n").unwrap();
        std::fs::create_dir(ws.join("real")).unwrap();
        std::fs::write(ws.join("real/inner.txt"), "keep\n").unwrap();
        symlink("real.txt", ws.join("inside-link")).unwrap();
        symlink("real", ws.join("dir-link")).unwrap();
        symlink(s.0.join("outside/secret.txt"), ws.join("out-link")).unwrap();
        let keep = patch::hash(b"keep\n");
        for path in ["inside-link", "dir-link/inner.txt", "out-link", "../outside/secret.txt", "missing.txt", "real"] {
            assert!(is_failed(&patch(&root, path, &edit("keep", "pwned"), &keep, 100)), "{path}");
        }
        assert_eq!(std::fs::read_to_string(ws.join("real.txt")).unwrap(), "keep\n");
        assert_eq!(std::fs::read_to_string(ws.join("real/inner.txt")).unwrap(), "keep\n");
        assert_eq!(std::fs::read_to_string(s.0.join("outside/secret.txt")).unwrap(), "secret");
    }

    #[test]
    fn symlinks_inside_are_listed_not_followed() {
        let (s, root) = scratch("listlinks");
        symlink(s.0.join("outside"), s.0.join("ws/out")).unwrap();
        match list(&root, ".") {
            Outcome::Listing { entries } => {
                assert_eq!(entries, vec![DirEntry { name: "out".into(), is_dir: false, size: None }])
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn working_dirs_stay_inside() {
        let (s, root) = scratch("cwd");
        std::fs::create_dir_all(s.0.join("ws/src")).unwrap();
        symlink(s.0.join("outside"), s.0.join("ws/out")).unwrap();
        assert_eq!(working_dir(&root, None).unwrap(), "/workspace");
        assert_eq!(working_dir(&root, Some("src")).unwrap(), "/workspace/src");
        assert!(working_dir(&root, Some("out")).is_err());
        assert!(working_dir(&root, Some("..")).is_err());
        assert!(working_dir(&root, Some("/tmp")).is_err());
        assert!(working_dir(&root, Some("missing")).is_err());
    }
}
